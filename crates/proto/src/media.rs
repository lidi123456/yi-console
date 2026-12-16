//! Magic-byte media sniffing shared by `yi-agentd` and `yi-client`.
//!
//! Prevents arbitrary file reads (such as `~/.ssh/id_rsa` or `.env`) via chat media
//! or single-file HTML preview tokens when file paths originate from model output.

/// Expected media category for strict magic-byte validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    Any,
}

/// Minimum header prefix length recommended for sniffing (fits >= 2 full MP3/ADTS frames).
pub const SNIFF_PREFIX_BYTES: usize = 4096;

/// Sniff a video or audio container from its leading bytes.
pub fn sniff_media(kind: MediaKind, head: &[u8]) -> Option<&'static str> {
    match kind {
        MediaKind::Video => sniff_video(head),
        MediaKind::Audio => sniff_audio(head),
        MediaKind::Any => sniff_video(head).or_else(|| sniff_audio(head)),
    }
}

/// Recognize common web-playable video containers by magic bytes:
/// MP4/M4V/MOV (`ftyp` or legacy QuickTime `moov`/`wide`), WebM/Matroska (EBML),
/// Ogg (`OggS`), and AVI (`RIFF....AVI `).
pub fn sniff_video(h: &[u8]) -> Option<&'static str> {
    if let Some(mime) = sniff_isobmff(h, true) {
        return Some(mime);
    }
    if let Some(mime) = sniff_ebml(h, true) {
        return Some(mime);
    }
    if h.starts_with(b"OggS") && h.len() >= 27 {
        return Some("video/ogg");
    }
    if h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"AVI " {
        return Some("video/x-msvideo");
    }
    None
}

/// Recognize common web-playable audio containers by magic bytes:
/// MP3 (ID3v2 tag or two consecutive valid MPEG audio frames), WAV (`RIFF....WAVE`),
/// FLAC (`fLaC`), Ogg (`OggS`), MP4/M4A (`ftyp`), WebM audio (EBML), and ADTS AAC (two frames).
pub fn sniff_audio(h: &[u8]) -> Option<&'static str> {
    if sniff_id3_mp3(h) || sniff_raw_mp3_two_frames(h) {
        return Some("audio/mpeg");
    }
    if h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if h.starts_with(b"fLaC") && h.len() >= 8 {
        return Some("audio/flac");
    }
    if h.starts_with(b"OggS") && h.len() >= 27 {
        return Some("audio/ogg");
    }
    if let Some(mime) = sniff_isobmff(h, false) {
        return Some(mime);
    }
    if let Some(mime) = sniff_ebml(h, false) {
        return Some(mime);
    }
    if sniff_adts_two_frames(h) {
        return Some("audio/aac");
    }
    None
}

/// Check that a file prefix looks like UTF-8 HTML (no NUL bytes, contains an HTML tag or doctype).
/// Rejects binary files, `.env` secrets, SSH private keys, and plain JSON.
pub fn sniff_html(h: &[u8]) -> bool {
    if h.is_empty() || h.contains(&0) {
        return false;
    }
    // Tolerate a truncated multi-byte UTF-8 char only at the very end of the prefix buffer.
    let valid = match std::str::from_utf8(h) {
        Ok(s) => s,
        Err(e) => {
            if e.error_len().is_some() || e.valid_up_to() == 0 {
                return false;
            }
            &std::str::from_utf8(&h[..e.valid_up_to()]).unwrap_or("")
        }
    };
    let lower = valid
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const MARKERS: &[&str] = &[
        "<!doctype html",
        "<html",
        "<head",
        "<body",
        "<canvas",
        "<svg",
        "<script",
        "<style",
        "<div",
        "<main",
        "<section",
        "<article",
        "<header",
        "<footer",
        "<nav",
        "<form",
        "<table",
        "<video",
        "<audio",
        "<iframe",
        "<meta",
        "<link",
        "<title",
        "<h1",
        "<h2",
        "<h3",
        "<p>",
        "<p ",
        "<span",
        "<button",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

fn sniff_isobmff(h: &[u8], prefer_video: bool) -> Option<&'static str> {
    if h.len() >= 12 && &h[4..8] == b"ftyp" {
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        if size != 1 && size < 12 {
            return None;
        }
        let brand = &h[8..12];
        if prefer_video {
            if brand == b"qt  " {
                return Some("video/quicktime");
            }
            return Some("video/mp4");
        } else {
            return Some("audio/mp4");
        }
    }
    // Legacy QuickTime `.mov` files sometimes begin with a `moov` or `wide` atom instead of `ftyp`.
    if prefer_video && h.len() >= 8 && (&h[4..8] == b"moov" || &h[4..8] == b"wide") {
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        if size == 1 || size >= 8 {
            return Some("video/quicktime");
        }
    }
    None
}

fn sniff_ebml(h: &[u8], prefer_video: bool) -> Option<&'static str> {
    if h.len() < 8 || !h.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return None;
    }
    if !prefer_video {
        return Some("audio/webm");
    }
    if h.windows(4).any(|w| w == b"webm") {
        return Some("video/webm");
    }
    if h.windows(8).any(|w| w == b"matroska") {
        return Some("video/x-matroska");
    }
    Some("video/webm")
}

fn sniff_id3_mp3(h: &[u8]) -> bool {
    h.len() >= 10
        && &h[..3] == b"ID3"
        && h[3] < 0xFF
        && h[4] < 0xFF
        && ((h[6] | h[7] | h[8] | h[9]) & 0x80) == 0
}

/// Parse an MPEG-1/2/2.5 audio frame header at `offset` and return its exact byte length.
fn mp3_frame_len(h: &[u8], offset: usize) -> Option<usize> {
    let b = h.get(offset..offset + 4)?;
    if b[0] != 0xFF || (b[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (b[1] >> 3) & 0x03; // 0=2.5, 1=reserved, 2=2, 3=1
    let layer = (b[1] >> 1) & 0x03; // 0=reserved, 1=III, 2=II, 3=I
    if version == 1 || layer == 0 {
        return None;
    }
    let bitrate_idx = ((b[2] >> 4) & 0x0F) as usize;
    let sr_idx = ((b[2] >> 2) & 0x03) as usize;
    let padding = ((b[2] >> 1) & 0x01) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }

    const SR_V1: [usize; 3] = [44100, 48000, 32000];
    const SR_V2: [usize; 3] = [22050, 24000, 16000];
    const SR_V25: [usize; 3] = [11025, 12000, 8000];
    let sr = match version {
        3 => SR_V1[sr_idx],
        2 => SR_V2[sr_idx],
        0 => SR_V25[sr_idx],
        _ => return None,
    };

    const BR_V1_L1: [usize; 15] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448];
    const BR_V1_L2: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    const BR_V1_L3: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const BR_V2_L1: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256];
    const BR_V2_L23: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

    let kbps = match (version == 3, layer) {
        (true, 3) => BR_V1_L1[bitrate_idx],
        (true, 2) => BR_V1_L2[bitrate_idx],
        (true, 1) => BR_V1_L3[bitrate_idx],
        (false, 3) => BR_V2_L1[bitrate_idx],
        (false, 2 | 1) => BR_V2_L23[bitrate_idx],
        _ => return None,
    };
    let bps = kbps * 1000;
    let frame_len = match (version == 3, layer) {
        (_, 3) => (12 * bps / sr + padding) * 4,
        (true, _) | (false, 2) => 144 * bps / sr + padding,
        (false, 1) => 72 * bps / sr + padding,
        _ => return None,
    };
    (frame_len >= 4).then_some(frame_len)
}

/// Require two consecutive valid MPEG audio frames to avoid 1/16384 false positives on random binary files.
fn sniff_raw_mp3_two_frames(h: &[u8]) -> bool {
    let Some(first_len) = mp3_frame_len(h, 0) else {
        return false;
    };
    mp3_frame_len(h, first_len).is_some()
}

fn adts_frame_len(h: &[u8], offset: usize) -> Option<usize> {
    let b = h.get(offset..offset + 7)?;
    if b[0] != 0xFF || (b[1] & 0xF6) != 0xF0 {
        return None;
    }
    let sr_idx = (b[2] >> 2) & 0x0F;
    if sr_idx >= 13 {
        return None;
    }
    let len = (((b[3] & 0x03) as usize) << 11) | ((b[4] as usize) << 3) | (((b[5] >> 5) & 0x07) as usize);
    (len >= 7).then_some(len)
}

fn sniff_adts_two_frames(h: &[u8]) -> bool {
    let Some(first_len) = adts_frame_len(h, 0) else {
        return false;
    };
    adts_frame_len(h, first_len).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_mp4_mov_webm_ogg_and_rejects_secrets() {
        assert_eq!(sniff_video(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00"), Some("video/mp4"));
        assert_eq!(sniff_video(b"\x00\x00\x00\x14ftypqt  \x20\x05\x03\x00"), Some("video/quicktime"));
        assert_eq!(sniff_video(b"\x00\x00\x00\x08wide"), Some("video/quicktime"));
        assert_eq!(sniff_video(b"\x00\x00\x01\x00moov\x00\x00"), Some("video/quicktime"));
        assert_eq!(sniff_video(b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01webm"), Some("video/webm"));
        assert_eq!(sniff_video(b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01matroska"), Some("video/x-matroska"));
        assert_eq!(sniff_video(b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01"), Some("video/ogg"));
        assert_eq!(sniff_video(b"RIFF\x24\x00\x00\x00AVI "), Some("video/x-msvideo"));
        assert_eq!(sniff_video(b"-----BEGIN OPENSSH PRIVATE KEY-----\n"), None);
        assert_eq!(sniff_video(b"SECRET_KEY=12345\n"), None);
    }

    #[test]
    fn sniffs_audio_including_two_frame_raw_mp3_and_rejects_single_sync() {
        assert_eq!(sniff_audio(b"ID3\x03\x00\x00\x00\x00\x00\x10"), Some("audio/mpeg"));
        assert_eq!(sniff_audio(b"RIFF\x24\x00\x00\x00WAVE"), Some("audio/wav"));
        assert_eq!(sniff_audio(b"fLaC\x00\x00\x00\x22"), Some("audio/flac"));
        assert_eq!(sniff_audio(b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00"), Some("audio/mp4"));

        // MPEG-1 Layer III 128kbps 44.1kHz no padding -> 417 bytes/frame
        let hdr = [0xFFu8, 0xFB, 0x90, 0x00];
        let mut single = vec![0u8; 600];
        single[..4].copy_from_slice(&hdr);
        assert_eq!(sniff_audio(&single), None, "single sync header must not pass raw MP3 sniff");

        let mut two_frames = vec![0u8; 900];
        two_frames[..4].copy_from_slice(&hdr);
        two_frames[417..421].copy_from_slice(&hdr);
        assert_eq!(sniff_audio(&two_frames), Some("audio/mpeg"));
    }

    #[test]
    fn sniffs_html_and_rejects_secrets_and_binaries() {
        assert!(sniff_html(b"<!DOCTYPE html><html><body>hi</body></html>"));
        assert!(sniff_html(b"  <canvas id=\"c\"></canvas><script>draw()</script>"));
        assert!(sniff_html(b"\xEF\xBB\xBF<svg viewBox=\"0 0 10 10\"></svg>"));
        assert!(!sniff_html(b"API_KEY=secret\nDB_PASS=123\n"));
        assert!(!sniff_html(b"-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(!sniff_html(b"{\"token\": \"abc\"}"));
        assert!(!sniff_html(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"));
    }
}
