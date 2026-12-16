//! Save a Spotify song as an ordinary Ogg Vorbis file, without re-encoding it.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// Where Spotify's header keeps the song's loudness data: four
/// little-endian `f32`s, track gain (dB), track peak, album gain (dB) and
/// album peak, as librespot's player reads them.
const SPOTIFY_NORMALISATION_START: u64 = 144;

/// Spotify's gains bring a song to -14 LUFS (its "Normal" level, which
/// librespot plays with no pregain). ReplayGain 2.0 aims at -18 LUFS, so
/// its gain is 4 dB lower; peaks are linear sample levels in both.
const REPLAYGAIN_OFFSET_DB: f32 = -4.0;

/// Temporary files a download left behind (the app was closed or killed
/// mid-song) are removed once they are this old; younger ones may belong
/// to a download still running into the same folder.
const STALE_TEMPORARY_AGE: Duration = Duration::from_secs(60 * 60);

const TEMPORARY_PREFIX: &str = ".spotifast-download-";

/// Names Windows reserves for devices: no file or folder may use one as its
/// name before the first dot, whatever follows.
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// `text` made safe as a file or folder name on Linux, macOS and Windows,
/// at most `limit` bytes, or empty when nothing usable is left.
fn safe_name(text: &str, limit: usize) -> String {
    let mut name = String::new();
    for character in text.chars() {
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
    let mut end = name.len().min(limit);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let name = name[..end].trim_end_matches([' ', '.']);
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    if WINDOWS_RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        format!("_{name}")
    } else {
        name.to_string()
    }
}

pub fn suggested_filename(artists: &str, title: &str) -> String {
    let base = match (artists.is_empty(), title.is_empty()) {
        (false, false) => format!("{artists} - {title}"),
        (false, true) => artists.to_string(),
        (true, false) => title.to_string(),
        (true, true) => String::new(),
    };
    let name = safe_name(&base, 180);
    if name.is_empty() {
        "Spotify song.ogg".into()
    } else {
        format!("{name}.ogg")
    }
}

/// The folder a collection is saved in: its name, or, when nothing of the
/// name is usable, the kind and Spotify ID, so two such collections never
/// share a folder.
fn collection_folder(name: &str, kind: &str, id: &str) -> String {
    let folder = safe_name(name, 180);
    if folder.is_empty() {
        format!("Spotify {kind} {id}")
    } else {
        folder
    }
}

/// A song's place in an album, put before its filename so the folder lists
/// the album in order: "03", or "2-03" on an album with several discs.
/// `width` is the digits of the album's highest track number, at least two.
fn album_position(track: &Track, several_discs: bool, width: usize) -> Option<String> {
    let number = track.track_number?;
    Some(if several_discs {
        format!("{}-{number:0width$}", track.disc_number.unwrap_or(1))
    } else {
        format!("{number:0width$}")
    })
}

/// One filename per song in a collection, in the collection's order, with
/// the song's album position first when it has one. Songs that would share
/// a name (a live take and the studio one, both "Artist - Title") get
/// " (2)", " (3)" and so on, compared without case because Windows and
/// macOS folders ignore it. The same collection gets the same names on
/// every download, so a repeat download finds what it saved.
fn collection_filenames<'a>(
    songs: impl IntoIterator<Item = (Option<&'a str>, &'a str, &'a str)>,
) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    songs
        .into_iter()
        .map(|(position, artists, title)| {
            let name = suggested_filename(artists, title);
            let name = match position {
                Some(position) => format!("{position} - {name}"),
                None => name,
            };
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

/// An extended M3U playlist of the saved songs, in the playlist's order,
/// naming each file relative to the playlist file beside it.
fn playlist_file<'a>(songs: impl IntoIterator<Item = (&'a str, &'a Track)>) -> String {
    let mut playlist = String::from("#EXTM3U\n");
    for (filename, track) in songs {
        let label = match (track.artist_names(), track.name.as_str()) {
            (artists, "") => artists,
            (artists, title) if artists.is_empty() => title.to_string(),
            (artists, title) => format!("{artists} - {title}"),
        };
        let label: String = label.chars().filter(|c| !c.is_control()).collect();
        playlist.push_str(&format!(
            "#EXTINF:{},{label}\n{filename}\n",
            track.duration_ms.div_ceil(1000)
        ));
    }
    playlist
}

/// Replace `destination` with `contents` without ever leaving it half
/// written.
fn write_replacing(destination: &Path, contents: &[u8]) -> std::io::Result<()> {
    let temporary = destination.with_file_name(format!(
        "{TEMPORARY_PREFIX}{:016x}.tmp",
        rand::random::<u64>()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.flush()?;
        drop(file);
        if cfg!(windows) && destination.exists() {
            std::fs::remove_file(destination)?;
        }
        std::fs::rename(&temporary, destination)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Remove download temporaries older than `STALE_TEMPORARY_AGE` from
/// `folder`. Best effort: a file that cannot be read or removed stays.
fn remove_stale_temporaries(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(TEMPORARY_PREFIX) || !name.ends_with(".tmp") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_TEMPORARY_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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
    // ARTIST carries the credit as one line for players that show a single
    // value; ARTISTS lists each artist, which music libraries file under.
    tags.set_artist(track.artist_names());
    for artist in track
        .artists
        .iter()
        .filter(|artist| !artist.name.is_empty())
    {
        tags.push(TagItem::new(
            ItemKey::TrackArtists,
            ItemValue::Text(artist.name.clone()),
        ));
    }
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

/// Spotify's loudness data for a song, as stored in its file header.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Loudness {
    track_gain_db: f32,
    track_peak: f32,
    album_gain_db: f32,
    album_peak: f32,
}

impl Loudness {
    /// Read the header's loudness data, or `None` when it is missing or
    /// holds values no song has (an empty header reads as zero peaks).
    fn read<R: Read + Seek>(source: &mut R) -> Option<Self> {
        source
            .seek(SeekFrom::Start(SPOTIFY_NORMALISATION_START))
            .ok()?;
        let mut bytes = [0; 16];
        source.read_exact(&mut bytes).ok()?;
        let value = |at: usize| f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let loudness = Self {
            track_gain_db: value(0),
            track_peak: value(4),
            album_gain_db: value(8),
            album_peak: value(12),
        };
        let gain = |gain: f32| gain.is_finite() && (-60.0..=60.0).contains(&gain);
        let peak = |peak: f32| peak.is_finite() && peak > 0.0 && peak <= 4.0;
        (gain(loudness.track_gain_db)
            && gain(loudness.album_gain_db)
            && peak(loudness.track_peak)
            && peak(loudness.album_peak))
        .then_some(loudness)
    }

    /// Write the data as ReplayGain 2.0 tags, which other players use to
    /// level songs the way Spotify does.
    fn tag(&self, tags: &mut Tag) {
        let gain = |gain: f32| format!("{:.2} dB", gain + REPLAYGAIN_OFFSET_DB);
        let peak = |peak: f32| format!("{peak:.6}");
        for (key, value) in [
            (ItemKey::ReplayGainTrackGain, gain(self.track_gain_db)),
            (ItemKey::ReplayGainTrackPeak, peak(self.track_peak)),
            (ItemKey::ReplayGainAlbumGain, gain(self.album_gain_db)),
            (ItemKey::ReplayGainAlbumPeak, peak(self.album_peak)),
        ] {
            tags.insert(TagItem::new(key, ItemValue::Text(value)));
        }
    }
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
    /// Each song that could not be saved, as "Title: reason".
    pub failed: Vec<String>,
    /// The download was cancelled before every song was tried.
    pub cancelled: bool,
}

/// Download an album or playlist into a folder named after it inside
/// `destination`. `progress` hears (songs tried, songs in the collection)
/// once the songs are known and after each song; setting `cancel` stops
/// the download before its next song.
pub async fn export_collection(
    session: Session,
    uri: &str,
    name: &str,
    bitrate_kbps: u16,
    destination: PathBuf,
    cancel: Arc<AtomicBool>,
    progress: impl Fn(usize, usize),
) -> Result<CollectionExport> {
    let collection = SpotifyUri::from_uri(uri).context("This collection cannot be downloaded")?;
    let (tracks, kind, id) = match &collection {
        SpotifyUri::Album { id } => {
            let album = SessionAlbum::get(&session, &collection)
                .await
                .context("Could not read the album")?;
            let tracks =
                crate::session_reads::album_tracks(&session, &[crate::session_reads::album(album)])
                    .await
                    .map_err(|error| anyhow!("Could not read the album: {error:?}"))?;
            (tracks, "album", id.to_base62())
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
            (tracks, "playlist", id)
        }
        _ => bail!("Only albums and playlists can be downloaded"),
    };
    let folder = collection_folder(name, kind, &id);
    let destination = destination.join(&folder);
    std::fs::create_dir_all(&destination).context("Could not create the download folder")?;
    remove_stale_temporaries(&destination);
    let total = tracks.len();
    progress(0, total);

    // An album's files start with their track number, so the folder lists
    // them in album order; a playlist's order goes in a playlist file.
    let album = kind == "album";
    let several_discs = tracks
        .iter()
        .any(|track| track.disc_number.is_some_and(|disc| disc > 1));
    let width = tracks
        .iter()
        .filter_map(|track| track.track_number)
        .max()
        .map_or(2, |highest| highest.to_string().len().max(2));
    let positions: Vec<Option<String>> = tracks
        .iter()
        .map(|track| {
            album
                .then(|| album_position(track, several_discs, width))
                .flatten()
        })
        .collect();
    let artists: Vec<String> = tracks.iter().map(Track::artist_names).collect();
    let filenames = collection_filenames(tracks.iter().enumerate().map(|(index, track)| {
        (
            positions[index].as_deref(),
            artists[index].as_str(),
            track.name.as_str(),
        )
    }));

    let mut saved = 0;
    let mut failed = Vec::new();
    let mut cancelled = false;
    let mut present = vec![false; total];
    let mut covers: std::collections::HashMap<String, Option<Picture>> =
        std::collections::HashMap::new();
    for (index, (track, filename)) in tracks.iter().zip(&filenames).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let path = destination.join(filename);
        // Downloading the collection again fetches only what is missing:
        // songs that failed last time and songs added since.
        if already_saved(&path) {
            saved += 1;
            present[index] = true;
            progress(index + 1, total);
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
        match export_tagged(session.clone(), track, cover, bitrate_kbps, path).await {
            Ok(_) => {
                saved += 1;
                present[index] = true;
            }
            Err(error) => {
                log::warn!("couldn't download {}: {error:#}", track.uri);
                let title = if track.name.is_empty() {
                    track.uri.as_str()
                } else {
                    track.name.as_str()
                };
                failed.push(format!("{title}: {error:#}"));
            }
        }
        progress(index + 1, total);
    }

    if !album {
        let playlist = playlist_file(
            filenames
                .iter()
                .zip(&tracks)
                .zip(&present)
                .filter(|(_, present)| **present)
                .map(|((filename, track), _)| (filename.as_str(), track)),
        );
        if let Err(error) = write_replacing(
            &destination.join(format!("{folder}.m3u8")),
            playlist.as_bytes(),
        ) {
            log::warn!("couldn't write the playlist file for {uri}: {error}");
        }
    }
    Ok(CollectionExport {
        destination,
        saved,
        total,
        failed,
        cancelled,
    })
}

pub async fn export(
    session: Session,
    track: &Track,
    bitrate_kbps: u16,
    destination: PathBuf,
) -> Result<PathBuf> {
    if let Some(folder) = destination.parent() {
        remove_stale_temporaries(folder);
    }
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

fn write_ogg<R: Read + Seek>(mut source: R, mut tags: Tag, destination: &Path) -> Result<()> {
    if let Some(loudness) = Loudness::read(&mut source) {
        loudness.tag(&mut tags);
    }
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
            "{TEMPORARY_PREFIX}{:016x}.tmp",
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
            (None, "Artist", "Song"),
            (None, "Artist", "Other"),
            (None, "Artist", "Song"),
            (None, "ARTIST", "song"),
            (None, "Artist", "Song (2)"),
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
    fn names_windows_reserves_are_kept_usable() {
        assert_eq!(suggested_filename("", "CON"), "_CON.ogg");
        assert_eq!(suggested_filename("", "nul.txt"), "_nul.txt.ogg");
        assert_eq!(suggested_filename("", "Console"), "Console.ogg");
        assert_eq!(suggested_filename("Aux", "Song"), "Aux - Song.ogg");
        assert_eq!(collection_folder("com1", "album", "id"), "_com1");
    }

    #[test]
    fn a_collection_without_a_usable_name_gets_its_own_folder() {
        assert_eq!(
            collection_folder("Road Trip", "playlist", "abc"),
            "Road Trip"
        );
        assert_eq!(collection_folder("A/B: C", "album", "abc"), "A_B_ C");
        assert_eq!(
            collection_folder(" ... ", "playlist", "37i9dQ"),
            "Spotify playlist 37i9dQ"
        );
        assert_eq!(collection_folder("", "album", "4aaw"), "Spotify album 4aaw");
        // Unlike a song's name, a folder keeps a name that ends in ".ogg".
        assert_eq!(
            collection_folder("Best of.ogg", "playlist", "x"),
            "Best of.ogg"
        );
    }

    #[test]
    fn album_files_start_with_their_place_on_the_album() {
        let song = |disc, number| Track {
            disc_number: Some(disc),
            track_number: Some(number),
            ..Default::default()
        };
        assert_eq!(album_position(&song(1, 3), false, 2).as_deref(), Some("03"));
        assert_eq!(
            album_position(&song(2, 7), true, 2).as_deref(),
            Some("2-07")
        );
        assert_eq!(
            album_position(&song(1, 7), false, 3).as_deref(),
            Some("007")
        );
        assert_eq!(album_position(&Track::default(), false, 2), None);
        let names = collection_filenames([
            (Some("01"), "Artist", "Intro"),
            (Some("02"), "Artist", "Intro"),
            (None, "Artist", "Intro"),
        ]);
        assert_eq!(
            names,
            [
                "01 - Artist - Intro.ogg",
                "02 - Artist - Intro.ogg",
                "Artist - Intro.ogg",
            ]
        );
    }

    #[test]
    fn a_playlist_file_lists_the_saved_songs_in_order() {
        use crate::api::models::ArtistRef;
        let song = |artists: &[&str], name: &str, duration_ms| Track {
            name: name.into(),
            artists: artists
                .iter()
                .map(|name| ArtistRef {
                    name: (*name).into(),
                    ..Default::default()
                })
                .collect(),
            duration_ms,
            ..Default::default()
        };
        let first = song(&["A", "B"], "One", 61_200);
        let second = song(&[], "Two\nlines", 1_000);
        assert_eq!(
            playlist_file([("A, B - One.ogg", &first), ("Two_lines.ogg", &second)]),
            "#EXTM3U\n#EXTINF:62,A, B - One\nA, B - One.ogg\n#EXTINF:1,Twolines\nTwo_lines.ogg\n"
        );
        assert_eq!(playlist_file([]), "#EXTM3U\n");
    }

    #[test]
    fn writing_a_file_replaces_it_whole() {
        let folder = temporary_directory();
        let path = folder.join("Mix.m3u8");
        write_replacing(&path, b"first").unwrap();
        write_replacing(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn only_old_download_temporaries_are_removed() {
        let folder = temporary_directory();
        let old = folder.join(".spotifast-download-0000000000000001.tmp");
        let fresh = folder.join(".spotifast-download-0000000000000002.tmp");
        let other = folder.join("notes.tmp");
        let song = folder.join("Artist - Song.ogg");
        for path in [&old, &fresh, &other, &song] {
            std::fs::write(path, b"x").unwrap();
        }
        let long_ago = std::time::SystemTime::now() - STALE_TEMPORARY_AGE * 2;
        for path in [&old, &other, &song] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        remove_stale_temporaries(&folder);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists());
        assert!(song.exists());
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn header_with_loudness(values: [f32; 4]) -> Vec<u8> {
        let mut header = vec![0; SPOTIFY_OGG_HEADER_END as usize];
        for (index, value) in values.iter().enumerate() {
            let at = SPOTIFY_NORMALISATION_START as usize + index * 4;
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        header
    }

    #[test]
    fn spotifys_loudness_becomes_replaygain() {
        let read = |values| Loudness::read(&mut Cursor::new(header_with_loudness(values)));
        let loudness = read([-6.5, 0.98, -5.25, 1.0]).unwrap();
        assert_eq!(
            loudness,
            Loudness {
                track_gain_db: -6.5,
                track_peak: 0.98,
                album_gain_db: -5.25,
                album_peak: 1.0,
            }
        );
        let mut tags = Tag::new(TagType::VorbisComments);
        loudness.tag(&mut tags);
        assert_eq!(
            tags.get_string(ItemKey::ReplayGainTrackGain),
            Some("-10.50 dB")
        );
        assert_eq!(
            tags.get_string(ItemKey::ReplayGainTrackPeak),
            Some("0.980000")
        );
        assert_eq!(
            tags.get_string(ItemKey::ReplayGainAlbumGain),
            Some("-9.25 dB")
        );
        assert_eq!(
            tags.get_string(ItemKey::ReplayGainAlbumPeak),
            Some("1.000000")
        );

        // An empty header, or values no song has, add no loudness tags.
        assert_eq!(read([0.0; 4]), None);
        assert_eq!(read([f32::NAN, 1.0, 0.0, 1.0]), None);
        assert_eq!(read([200.0, 1.0, 0.0, 1.0]), None);
        assert_eq!(Loudness::read(&mut Cursor::new(vec![0; 150])), None);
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
        let mut source = header_with_loudness([-3.0, 0.9, -2.0, 0.95]);
        source.extend_from_slice(include_bytes!("testdata/export-metadata.ogg"));
        let cover_bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
        let mut cover = Picture::from_reader(&mut cover_bytes.as_slice()).unwrap();
        cover.set_pic_type(PictureType::CoverFront);
        let track = Track {
            name: "A song".into(),
            artists: vec![
                ArtistRef {
                    name: "An artist".into(),
                    ..Default::default()
                },
                ArtistRef {
                    name: "A guest".into(),
                    ..Default::default()
                },
            ],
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
        assert_eq!(tag.artist().as_deref(), Some("An artist, A guest"));
        assert_eq!(
            tag.get_strings(ItemKey::TrackArtists).collect::<Vec<_>>(),
            ["An artist", "A guest"]
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainTrackGain),
            Some("-7.00 dB")
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainAlbumPeak),
            Some("0.950000")
        );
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
