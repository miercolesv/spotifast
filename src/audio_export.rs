//! Save a Spotify song as an ordinary Ogg Vorbis file, without re-encoding it.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use librespot_audio::{AudioDecrypt, AudioFile};
use librespot_core::{Session, SpotifyId, SpotifyUri};
use librespot_metadata::{
    Album as SessionAlbum, Metadata as _,
    audio::{AudioFileFormat, AudioItem},
    track::Tracks,
};
use lofty::{
    config::WriteOptions,
    picture::{Picture, PictureType},
    tag::{Accessor, ItemKey, ItemValue, Tag, TagExt, TagItem, TagType},
};

use crate::api::models::Track;

const SPOTIFY_OGG_HEADER_END: u64 = 0xa7;

pub fn suggested_filename(artists: &str, title: &str) -> String {
    let mut name = String::new();
    let base = match (artists.is_empty(), title.is_empty()) {
        (false, false) => format!("{artists} - {title}"),
        (false, true) => artists.to_string(),
        (true, false) => title.to_string(),
        (true, true) => String::new(),
    };
    for character in base.chars() {
        if character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            name.push('_');
        } else {
            name.push(character);
        }
    }
    let name = name.trim_matches([' ', '.']);
    let mut end = name.len().min(180);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let name = name[..end].trim_end_matches([' ', '.']);
    if name.is_empty() {
        "Spotify song.ogg".into()
    } else {
        format!("{name}.ogg")
    }
}

/// One filename per song in a collection, in the collection's order. Songs
/// that would share a name (a live take and the studio one, both "Artist -
/// Title") get " (2)", " (3)" and so on, compared without case because
/// Windows and macOS folders ignore it. The same collection gets the same
/// names on every download, so a repeat download finds what it saved.
fn collection_filenames<'a>(songs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    songs
        .into_iter()
        .map(|(artists, title)| {
            let name = suggested_filename(artists, title);
            let stem = name.trim_end_matches(".ogg").to_string();
            let mut candidate = name;
            let mut number = 2;
            while !taken.insert(candidate.to_lowercase()) {
                candidate = format!("{stem} ({number}).ogg");
                number += 1;
            }
            candidate
        })
        .collect()
}

/// Whether a collection download already saved this file. A finished
/// download is renamed into place only once complete (`write_ogg`), so any
/// non-empty file under the name is a song saved before.
fn already_saved(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn formats(bitrate_kbps: u16) -> [AudioFileFormat; 3] {
    match bitrate_kbps {
        96 => [
            AudioFileFormat::OGG_VORBIS_96,
            AudioFileFormat::OGG_VORBIS_160,
            AudioFileFormat::OGG_VORBIS_320,
        ],
        160 => [
            AudioFileFormat::OGG_VORBIS_160,
            AudioFileFormat::OGG_VORBIS_96,
            AudioFileFormat::OGG_VORBIS_320,
        ],
        _ => [
            AudioFileFormat::OGG_VORBIS_320,
            AudioFileFormat::OGG_VORBIS_160,
            AudioFileFormat::OGG_VORBIS_96,
        ],
    }
}

async fn available_item(session: &Session, uri: SpotifyUri) -> Result<AudioItem> {
    let item = AudioItem::get_file(session, uri)
        .await
        .context("Spotify could not supply this song")?;
    if item.availability.is_ok() && !item.files.is_empty() {
        return Ok(item);
    }
    if let Some(Tracks(alternatives)) = item.alternatives {
        for alternative in alternatives {
            let Ok(item) = AudioItem::get_file(session, alternative).await else {
                continue;
            };
            if item.availability.is_ok() && !item.files.is_empty() {
                return Ok(item);
            }
        }
    }
    bail!("This song is not available for download")
}

fn tags(track: &Track, cover: Option<Picture>) -> Tag {
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.set_title(track.name.clone());
    tags.set_artist(track.artist_names());
    if let Some(number) = track.track_number {
        tags.set_track(number);
    }
    if let Some(number) = track.disc_number {
        tags.set_disk(number);
    }
    if let Some(album) = &track.album {
        tags.set_album(album.name.clone());
        let artists = album
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !artists.is_empty() {
            tags.insert(TagItem::new(ItemKey::AlbumArtist, ItemValue::Text(artists)));
        }
        if let Some(date) = &album.release_date {
            tags.insert(TagItem::new(
                ItemKey::RecordingDate,
                ItemValue::Text(date.clone()),
            ));
        }
        if let Some(total) = album.total_tracks {
            tags.set_track_total(total);
        }
        if !album.genres.is_empty() {
            tags.set_genre(album.genres.join(", "));
        }
    }
    if let Some(cover) = cover {
        tags.push_picture(cover);
    }
    tags
}

async fn download_cover(session: &Session, url: &str) -> Option<Picture> {
    let request = http::Request::builder()
        .method(http::Method::GET)
        .uri(url)
        .body(Vec::new().into())
        .ok()?;
    let bytes = session.http_client().request_body(request).await.ok()?;
    let mut picture = Picture::from_reader(&mut bytes.as_ref()).ok()?;
    picture.set_pic_type(PictureType::CoverFront);
    Some(picture)
}

pub struct CollectionExport {
    pub destination: PathBuf,
    pub saved: usize,
    pub total: usize,
}

pub async fn export_collection(
    session: Session,
    uri: &str,
    name: &str,
    bitrate_kbps: u16,
    destination: PathBuf,
) -> Result<CollectionExport> {
    let collection = SpotifyUri::from_uri(uri).context("This collection cannot be downloaded")?;
    let tracks = match &collection {
        SpotifyUri::Album { .. } => {
            let album = SessionAlbum::get(&session, &collection)
                .await
                .context("Could not read the album")?;
            crate::session_reads::album_tracks(&session, &[crate::session_reads::album(album)])
                .await
                .map_err(|error| anyhow!("Could not read the album: {error:?}"))?
        }
        SpotifyUri::Playlist { id, .. } => {
            let id = id.to_base62();
            let mut tracks = Vec::new();
            let mut offset = 0;
            loop {
                let page = crate::session_reads::rows_page(&session, &id, offset, 50, true)
                    .await
                    .map_err(|error| anyhow!("Could not read the playlist: {error:?}"))?;
                let more = page.next.is_some();
                tracks.extend(
                    page.items
                        .into_iter()
                        .filter_map(|row| match row.playable() {
                            Some(crate::api::models::PlayableItem::Track(track))
                                if !track.is_local =>
                            {
                                Some(track.clone())
                            }
                            _ => None,
                        }),
                );
                if !more {
                    break;
                }
                offset += 50;
            }
            tracks
        }
        _ => bail!("Only albums and playlists can be downloaded"),
    };
    let folder_name = suggested_filename("", name);
    let destination = destination.join(folder_name.trim_end_matches(".ogg"));
    std::fs::create_dir_all(&destination).context("Could not create the download folder")?;
    let total = tracks.len();
    let mut saved = 0;
    let mut covers: std::collections::HashMap<String, Option<Picture>> =
        std::collections::HashMap::new();
    let artists: Vec<String> = tracks.iter().map(Track::artist_names).collect();
    let filenames = collection_filenames(
        artists
            .iter()
            .zip(&tracks)
            .map(|(artists, track)| (artists.as_str(), track.name.as_str())),
    );
    for (track, filename) in tracks.into_iter().zip(filenames) {
        let path = destination.join(filename);
        // Downloading the collection again fetches only what is missing:
        // songs that failed last time and songs added since.
        if already_saved(&path) {
            saved += 1;
            continue;
        }
        let cover_url = track.image(640).map(str::to_owned);
        let cover = match &cover_url {
            Some(url) => match covers.get(url) {
                Some(cover) => cover.clone(),
                None => {
                    let cover = download_cover(&session, url).await;
                    covers.insert(url.clone(), cover.clone());
                    cover
                }
            },
            None => None,
        };
        if export_tagged(session.clone(), &track, cover, bitrate_kbps, path)
            .await
            .is_ok()
        {
            saved += 1;
        }
    }
    Ok(CollectionExport {
        destination,
        saved,
        total,
    })
}

pub async fn export(
    session: Session,
    track: &Track,
    bitrate_kbps: u16,
    destination: PathBuf,
) -> Result<PathBuf> {
    let cover = match track.image(640) {
        Some(url) => download_cover(&session, url).await,
        None => None,
    };
    export_tagged(session, track, cover, bitrate_kbps, destination).await
}

async fn export_tagged(
    session: Session,
    track: &Track,
    cover: Option<Picture>,
    bitrate_kbps: u16,
    destination: PathBuf,
) -> Result<PathBuf> {
    let uri = SpotifyUri::from_uri(&track.uri).context("This song cannot be downloaded")?;
    if !matches!(uri, SpotifyUri::Track { .. }) {
        bail!("Only Spotify songs can be downloaded");
    }
    let track_id = SpotifyId::try_from(&uri).context("This song cannot be downloaded")?;
    let item = available_item(&session, uri).await?;
    let (format, file_id) = formats(bitrate_kbps)
        .into_iter()
        .find_map(|format| item.files.get(&format).map(|file_id| (format, *file_id)))
        .ok_or_else(|| anyhow!("Spotify has no Ogg Vorbis version of this song"))?;
    let bytes_per_second = match format {
        AudioFileFormat::OGG_VORBIS_96 => 12 * 1024,
        AudioFileFormat::OGG_VORBIS_160 => 20 * 1024,
        AudioFileFormat::OGG_VORBIS_320 => 40 * 1024,
        _ => unreachable!(),
    };
    let encrypted = AudioFile::open(&session, file_id, bytes_per_second)
        .await
        .context("Spotify could not supply the audio")?;
    let key = session
        .audio_key()
        .request(track_id, file_id)
        .await
        .context("Spotify could not supply the audio key")?;
    let decrypted = AudioDecrypt::new(Some(key), encrypted);
    let tags = tags(track, cover);
    tokio::task::spawn_blocking(move || {
        write_ogg(decrypted, tags, &destination).map(|_| destination)
    })
    .await
    .context("The download worker stopped unexpectedly")?
}

fn write_ogg<R: Read + Seek>(mut source: R, tags: Tag, destination: &Path) -> Result<()> {
    source
        .seek(SeekFrom::Start(SPOTIFY_OGG_HEADER_END))
        .context("Could not prepare the audio stream")?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = None;
    for _ in 0..10 {
        let path = parent.join(format!(
            ".spotifast-download-{:016x}.tmp",
            rand::random::<u64>()
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                temporary = Some((path, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("Could not create a temporary download file"),
        }
    }
    let (temporary_path, mut temporary) =
        temporary.ok_or_else(|| anyhow!("Could not create a temporary download file"))?;
    let result = (|| -> Result<()> {
        let mut header = [0; 4];
        source
            .read_exact(&mut header)
            .context("The downloaded audio is incomplete")?;
        if &header != b"OggS" {
            bail!("Spotify returned audio that is not Ogg Vorbis");
        }
        temporary
            .write_all(&header)
            .context("Could not write the download")?;
        std::io::copy(&mut source, &mut temporary).context("Could not write the download")?;
        temporary.flush().context("Could not finish the download")?;
        if !tags.is_empty() {
            temporary
                .rewind()
                .context("Could not prepare the download")?;
            tags.save_to(&mut temporary, WriteOptions::default())
                .context("Could not add song metadata and cover art")?;
        }
        temporary.flush().context("Could not finish the download")?;
        drop(temporary);
        if cfg!(windows) && destination.exists() {
            std::fs::remove_file(destination).context("Could not replace the existing file")?;
        }
        std::fs::rename(&temporary_path, destination).context("Could not save the download")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn temporary_directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "spotifast-audio-export-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn filenames_are_safe_and_bounded() {
        assert_eq!(
            suggested_filename("A/B", "Song: One?"),
            "A_B - Song_ One_.ogg"
        );
        assert_eq!(suggested_filename("", " . "), "Spotify song.ogg");
        let long = suggested_filename("artist", &"é".repeat(200));
        assert!(long.len() <= 184);
        assert!(long.ends_with(".ogg"));
    }

    #[test]
    fn songs_sharing_a_name_get_their_own_files() {
        let names = collection_filenames([
            ("Artist", "Song"),
            ("Artist", "Other"),
            ("Artist", "Song"),
            ("ARTIST", "song"),
            ("Artist", "Song (2)"),
        ]);
        assert_eq!(
            names,
            [
                "Artist - Song.ogg",
                "Artist - Other.ogg",
                "Artist - Song (2).ogg",
                "ARTIST - song (3).ogg",
                "Artist - Song (2) (2).ogg",
            ]
        );
    }

    #[test]
    fn only_a_saved_song_counts_as_already_downloaded() {
        let folder = temporary_directory();
        let saved = folder.join("saved.ogg");
        let empty = folder.join("empty.ogg");
        std::fs::write(&saved, b"OggS").unwrap();
        std::fs::write(&empty, b"").unwrap();
        assert!(already_saved(&saved));
        assert!(!already_saved(&empty));
        assert!(!already_saved(&folder.join("missing.ogg")));
        assert!(!already_saved(&folder));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_export_skips_spotifys_header_and_keeps_the_ogg_stream() {
        let folder = temporary_directory();
        let destination = folder.join("song.ogg");
        let encrypted: Vec<u8> = (0..=255).collect();
        let key = librespot_core::audio_key::AudioKey([7; 16]);
        let mut source = AudioDecrypt::new(Some(key), Cursor::new(encrypted));
        let mut plain = Vec::new();
        source.read_to_end(&mut plain).unwrap();
        plain[SPOTIFY_OGG_HEADER_END as usize..][..4].copy_from_slice(b"OggS");

        write_ogg(
            Cursor::new(&plain),
            Tag::new(TagType::VorbisComments),
            &destination,
        )
        .unwrap();

        assert_eq!(
            std::fs::read(&destination).unwrap(),
            &plain[SPOTIFY_OGG_HEADER_END as usize..]
        );
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_export_contains_text_tags_and_front_cover() {
        use crate::api::models::{Album, ArtistRef};
        use base64::Engine as _;
        use lofty::file::TaggedFileExt as _;

        let folder = temporary_directory();
        let destination = folder.join("tagged.ogg");
        let mut source = vec![0; SPOTIFY_OGG_HEADER_END as usize];
        source.extend_from_slice(include_bytes!("testdata/export-metadata.ogg"));
        let cover_bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
        let mut cover = Picture::from_reader(&mut cover_bytes.as_slice()).unwrap();
        cover.set_pic_type(PictureType::CoverFront);
        let track = Track {
            name: "A song".into(),
            artists: vec![ArtistRef {
                name: "An artist".into(),
                ..Default::default()
            }],
            track_number: Some(3),
            disc_number: Some(1),
            album: Some(Album {
                name: "An album".into(),
                artists: vec![ArtistRef {
                    name: "Album artist".into(),
                    ..Default::default()
                }],
                release_date: Some("2026-12-13".into()),
                total_tracks: Some(12),
                genres: vec!["Electronic".into()],
                ..Default::default()
            }),
            ..Default::default()
        };

        write_ogg(Cursor::new(source), tags(&track, Some(cover)), &destination).unwrap();

        let tagged = lofty::read_from_path(&destination).unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some("A song"));
        assert_eq!(tag.artist().as_deref(), Some("An artist"));
        assert_eq!(tag.album().as_deref(), Some("An album"));
        assert_eq!(tag.track(), Some(3));
        assert_eq!(tag.disk(), Some(1));
        assert_eq!(tag.track_total(), Some(12));
        assert_eq!(tag.genre().as_deref(), Some("Electronic"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Album artist"));
        assert_eq!(tag.get_string(ItemKey::RecordingDate), Some("2026-12-13"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
        assert_eq!(tag.pictures()[0].data(), cover_bytes);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_invalid_stream_leaves_no_partial_destination() {
        let folder = temporary_directory();
        let destination = folder.join("song.ogg");
        let source = Cursor::new(vec![0; SPOTIFY_OGG_HEADER_END as usize + 20]);

        write_ogg(source, Tag::new(TagType::VorbisComments), &destination).unwrap_err();

        assert!(!destination.exists());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
