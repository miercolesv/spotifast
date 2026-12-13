//! Save a Spotify song as an ordinary Ogg Vorbis file, without re-encoding it.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use librespot_audio::{AudioDecrypt, AudioFile};
use librespot_core::{Session, SpotifyId, SpotifyUri};
use librespot_metadata::{
    audio::{AudioFileFormat, AudioItem},
    track::Tracks,
};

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
        SpotifyUri::Album { .. } => crate::session_reads::album_tracks(
            &session,
            &[crate::api::models::Album {
                uri: uri.to_string(),
                ..Default::default()
            }],
        )
        .await
        .map_err(|error| anyhow!("Could not read the album: {error:?}"))?,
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
    for track in tracks {
        let filename = suggested_filename(&track.artist_names(), &track.name);
        if export(
            session.clone(),
            &track.uri,
            bitrate_kbps,
            destination.join(filename),
        )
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
    uri: &str,
    bitrate_kbps: u16,
    destination: PathBuf,
) -> Result<PathBuf> {
    let uri = SpotifyUri::from_uri(uri).context("This song cannot be downloaded")?;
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
    tokio::task::spawn_blocking(move || write_ogg(decrypted, &destination).map(|_| destination))
        .await
        .context("The download worker stopped unexpectedly")?
}

fn write_ogg<R: Read + Seek>(mut source: R, destination: &Path) -> Result<()> {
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
        match OpenOptions::new().write(true).create_new(true).open(&path) {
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
    fn an_export_skips_spotifys_header_and_keeps_the_ogg_stream() {
        let folder = temporary_directory();
        let destination = folder.join("song.ogg");
        let encrypted: Vec<u8> = (0..=255).collect();
        let key = librespot_core::audio_key::AudioKey([7; 16]);
        let mut source = AudioDecrypt::new(Some(key), Cursor::new(encrypted));
        let mut plain = Vec::new();
        source.read_to_end(&mut plain).unwrap();
        plain[SPOTIFY_OGG_HEADER_END as usize..][..4].copy_from_slice(b"OggS");

        write_ogg(Cursor::new(&plain), &destination).unwrap();

        assert_eq!(
            std::fs::read(&destination).unwrap(),
            &plain[SPOTIFY_OGG_HEADER_END as usize..]
        );
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_invalid_stream_leaves_no_partial_destination() {
        let folder = temporary_directory();
        let destination = folder.join("song.ogg");
        let source = Cursor::new(vec![0; SPOTIFY_OGG_HEADER_END as usize + 20]);

        write_ogg(source, &destination).unwrap_err();

        assert!(!destination.exists());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
