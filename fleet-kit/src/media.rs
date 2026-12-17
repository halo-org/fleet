//! Identify audio and video containers without decoding samples.

/// Whether the media type is one of the audio and video formats recognized by [`audio_video_type`].
#[must_use]
pub fn is_audio_video(media_type: &str) -> bool {
    matches!(
        media_type,
        "audio/wav" | "audio/mpeg" | "audio/mp4" | "video/mp4"
    )
}

/// Returns the media type of a recognized audio or video file.
///
/// This checks container headers, not that the tracks are playable.
#[must_use]
pub fn audio_video_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        let data = bytes.get(12..)?;
        return (chunks(data).any(|(kind, data)| kind == b"fmt " && data.len() >= 16)
            && chunks(data).any(|(kind, data)| kind == b"data" && !data.is_empty()))
        .then_some("audio/wav");
    }
    if mp3(bytes) {
        return Some("audio/mpeg");
    }
    mp4(bytes)
}

fn chunks(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    core::iter::from_fn(move || {
        let (kind, rest) = bytes.split_first_chunk()?;
        let (length, rest) = rest.split_first_chunk()?;
        let size = u32::from_le_bytes(*length) as usize;
        let (data, rest) = rest.split_at_checked(size)?;
        bytes = rest.get(size % 2..).unwrap_or_default();
        Some((kind, data))
    })
}

fn mp3(mut bytes: &[u8]) -> bool {
    if bytes.starts_with(b"ID3") {
        let Some((header, rest)) = bytes.split_first_chunk::<10>() else {
            return false;
        };
        let [_, _, _, _, _, _, a, b, c, d] = *header;
        if (a | b | c | d) >= 128 {
            return false;
        }
        let size = (usize::from(a) << 21)
            | (usize::from(b) << 14)
            | (usize::from(c) << 7)
            | usize::from(d);
        bytes = rest.get(size..).unwrap_or_default();
    }
    matches!(bytes, [0xff, version, rates, _, _, ..] if version & 0xe6 == 0xe2 && version & 0x18 != 0x08 && rates & 0xf0 != 0xf0 && rates & 0x0c != 0x0c)
}

fn boxes(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    core::iter::from_fn(move || {
        let (size, rest) = bytes.split_first_chunk()?;
        let (kind, rest) = rest.split_first_chunk()?;
        let (size, header) = match u32::from_be_bytes(*size) {
            0 => (bytes.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(*rest.first_chunk()?)).ok()?,
                16,
            ),
            size => (size as usize, 8),
        };
        let (item, rest) = bytes.split_at_checked(size)?;
        let data = item.get(header..)?;
        bytes = rest;
        Some((kind, data))
    })
}

fn mp4(bytes: &[u8]) -> Option<&'static str> {
    let (b"ftyp", brand) = boxes(bytes).next()? else {
        return None;
    };
    if brand.len() < 8
        || brand.starts_with(b"qt  ")
        || brand.starts_with(b"3gp")
        || brand.starts_with(b"3g2")
        || !boxes(bytes).any(|(kind, data)| kind == b"mdat" && !data.is_empty())
    {
        return None;
    }
    let (_, movie) = boxes(bytes).find(|(kind, _)| *kind == b"moov")?;
    let mut media_type = None;
    for (_, track) in boxes(movie).filter(|(kind, _)| *kind == b"trak") {
        let (_, media) = boxes(track).find(|(kind, _)| *kind == b"mdia")?;
        let (_, handler) = boxes(media).find(|(kind, _)| *kind == b"hdlr")?;
        match handler.get(8..12)? {
            b"vide" => return Some("video/mp4"),
            b"soun" => media_type = Some("audio/mp4"),
            _ => {}
        }
    }
    media_type
}
