//! Playing a file while it downloads.
//!
//! A media element's file used to be fetched whole before anything played.
//! Here an MP4 is fetched in byte ranges (RFC 9110 section 14): first its
//! `moov` box, which says where every sample is in the file and when it
//! plays (ISO/IEC 14496-12 8.6 and 8.7), then the samples, a chunk at a
//! time, into the same growing [`FrameStore`]s a `SourceBuffer` fills. The
//! element follows a [`Stream`] as it follows a MediaSource: it plays what
//! is there, waits where it runs out, and a seek to a part not yet fetched
//! moves the download there.
//!
//! What still goes the old way (fetched whole, then demuxed): servers
//! without range requests, small files, fragmented MP4, WebM and Ogg.

use crate::media::{self, AudioCodec, AudioInfo, Failure, FrameStore, MEDIA_ERR_NETWORK, MEDIA_ERR_SRC_NOT_SUPPORTED, Media, Packet, VideoCodec};
use slop_media::codec::ExternalCodec;
use slop_media::mp4::{Codec, Demuxer, SampleRef, TrackKind};
use slop_net::{Client, Destination, Request, RequestOptions};
use slop_url::Url;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Bytes asked for per request.
#[cfg(not(test))]
const CHUNK: u64 = 1 << 20;
/// Files up to this size are not worth the bookkeeping.
#[cfg(not(test))]
const SMALL: u64 = 4 << 20;
// Small enough that the 7.6 kB test clip takes several requests.
#[cfg(test)]
const CHUNK: u64 = 2048;
#[cfg(test)]
const SMALL: u64 = 1024;
/// The largest `moov` box read (a two-hour film has a few megabytes).
const MAX_MOOV: u64 = 64 << 20;

/// What a media element's fetch gives: a whole file, demuxed, or a file
/// that plays while it downloads.
pub enum Fetched {
    Whole(Media),
    Stream(Arc<Stream>),
}

/// A file being downloaded and played: its tracks' growing stores, and the
/// word the element and the download thread have with each other.
pub struct Stream {
    duration: f64,
    video: Option<(VideoCodec, (u32, u32), Arc<FrameStore>)>,
    audio: Option<(AudioInfo, Arc<FrameStore>)>,
    shared: Mutex<Shared>,
    stop: AtomicBool,
}

#[derive(Default)]
struct Shared {
    /// A position the element wants next (a seek), not yet seen by the download.
    want: Option<f64>,
    failure: Option<Failure>,
    /// Every sample is in the stores.
    ended: bool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stream {
    /// In seconds.
    pub fn duration(&self) -> f64 {
        self.duration
    }

    pub fn video_track(&self) -> Option<(VideoCodec, (u32, u32), Arc<FrameStore>)> {
        self.video.clone()
    }

    pub fn audio_track(&self) -> Option<(AudioInfo, Arc<FrameStore>)> {
        self.audio.clone()
    }

    /// The whole file is in.
    pub fn ended(&self) -> bool {
        lock(&self.shared).ended
    }

    /// A download error since the last call.
    pub fn take_failure(&self) -> Option<Failure> {
        lock(&self.shared).failure.take()
    }

    /// The element is going to `time`: fetch from there if it is not in yet.
    pub fn seek(&self, time: f64) {
        lock(&self.shared).want = Some(time);
    }

    /// The element is done with the file: the download stops.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The time ranges that can play: where every track has its frames.
    pub fn buffered(&self) -> Vec<(f64, f64)> {
        let video = self.video.as_ref().map(|v| v.2.ranges());
        let audio = self.audio.as_ref().map(|a| a.1.ranges());
        match (video, audio) {
            (Some(v), Some(a)) => intersect(&v, &a),
            (Some(r), None) | (None, Some(r)) => r,
            (None, None) => Vec::new(),
        }
    }
}

/// The parts two sorted lists of ranges have in common.
fn intersect(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        let (start, end) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 { i += 1 } else { j += 1 }
    }
    out
}

/// One byte range of the file. `Ok(None)`: the server gave the whole file
/// instead (no range support), in `whole`.
struct Ranged<'a> {
    client: &'a Client,
    url: Url,
    initiator: Option<Url>,
}

enum Part {
    /// The bytes asked for (perhaps fewer, at the end) and the file's size.
    Range(Vec<u8>, u64),
    /// The server does not do ranges: this is the whole file.
    Whole(Vec<u8>),
}

impl Ranged<'_> {
    fn get(&mut self, start: u64, end: u64) -> Result<Part, Failure> {
        let mut request = Request::get(&self.url).with_header("Range", &format!("bytes={start}-{}", end.saturating_sub(1)));
        let mut options = RequestOptions::default().with_destination(Destination::Media);
        if let Some(page) = &self.initiator {
            options = options.with_referrer(page);
        } else {
            options.navigation = false;
        }
        request.options = options;
        let response = self.client.request(&request).map_err(|e| (MEDIA_ERR_NETWORK, e.to_string()))?;
        // Later ranges go straight to where a redirect led.
        self.url = response.url.clone();
        match response.status {
            206 => {
                // Content-Range: bytes first-last/complete (RFC 9110 14.4).
                let total = response.headers.get("content-range").and_then(|v| v.rsplit('/').next()).and_then(|t| t.trim().parse::<u64>().ok());
                let first = response.headers.get("content-range").and_then(|v| v.trim().strip_prefix("bytes ")).and_then(|v| v.split('-').next()).and_then(|f| f.trim().parse::<u64>().ok());
                match (total, first) {
                    (Some(total), Some(first)) if first == start => Ok(Part::Range(response.body, total)),
                    _ => Err((MEDIA_ERR_NETWORK, "unusable Content-Range".into())),
                }
            }
            200 if start == 0 => Ok(Part::Whole(response.body)),
            200 => Err((MEDIA_ERR_NETWORK, "the server stopped answering range requests".into())),
            status => Err((MEDIA_ERR_NETWORK, format!("HTTP {status}"))),
        }
    }

    /// Exactly `start..end`, in chunks.
    fn exact(&mut self, start: u64, end: u64) -> Result<Vec<u8>, Failure> {
        let mut out = Vec::with_capacity((end - start) as usize);
        while (out.len() as u64) < end - start {
            let at = start + out.len() as u64;
            match self.get(at, end.min(at + CHUNK))? {
                Part::Range(bytes, _) if !bytes.is_empty() => out.extend_from_slice(&bytes),
                _ => return Err((MEDIA_ERR_NETWORK, "the file ended early".into())),
            }
        }
        out.truncate((end - start) as usize);
        Ok(out)
    }
}

/// A sample of a track we play: where it is, and the packet it becomes.
struct Entry {
    offset: u64,
    size: u64,
    video: bool,
    /// Without its data.
    packet: Packet,
    /// Presentation end.
    end: f64,
    done: bool,
}

/// Fetch `url` for a media element (on the calling thread): the whole file
/// demuxed, or, for an MP4 on a server that does ranges, a [`Stream`] whose
/// download carries on in a thread of its own. `initiator` is the page URL,
/// used for Mixed Content Level 2 checks and `SameSite` cookies.
pub fn fetch(client: &Arc<Client>, url: &Url, initiator: Option<Url>) -> Result<Fetched, Failure> {
    let mut ranged = Ranged { client, url: url.clone(), initiator: initiator.clone() };
    let (head, total) = match ranged.get(0, CHUNK)? {
        Part::Whole(body) => return whole(body),
        Part::Range(bytes, total) => (bytes, total),
    };
    if total > media::MAX_MEDIA_BYTES as u64 {
        return Err((MEDIA_ERR_NETWORK, "file too large to play".into()));
    }
    let rest = |ranged: &mut Ranged, mut body: Vec<u8>| -> Result<Fetched, Failure> {
        let more = ranged.exact(body.len() as u64, total)?;
        body.extend_from_slice(&more);
        whole(body)
    };
    if total <= SMALL || head.get(4..8) != Some(b"ftyp") || (head.len() as u64) < CHUNK.min(total) {
        return rest(&mut ranged, head);
    }
    // The top-level boxes (4.2: a 32-bit size and a type; size 1 means a
    // 64-bit size follows, 0 that the box runs to the end of the file),
    // up to `moov`, which may be after the media data.
    let mut at = 0u64;
    let (mut ftyp, mut moov) = (None, None);
    while at + 8 <= total && moov.is_none() {
        let header = if at + 16 <= head.len() as u64 { head[at as usize..at as usize + 16].to_vec() } else { ranged.exact(at, (at + 16).min(total))? };
        let size32 = u64::from(u32::from_be_bytes([header[0], header[1], header[2], header[3]]));
        let size = match size32 {
            0 => total - at,
            1 if header.len() >= 16 => u64::from_be_bytes([header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15]]),
            n => n,
        };
        if size < 8 || at + size > total {
            return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "mp4: a box runs past the end of the file".into()));
        }
        match &header[4..8] {
            b"ftyp" => ftyp = Some((at, size)),
            b"moov" => moov = Some((at, size)),
            _ => {}
        }
        at += size;
    }
    let (Some((ftyp_at, ftyp_size)), Some((moov_at, moov_size))) = (ftyp, moov) else {
        return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "mp4: no moov box".into()));
    };
    if moov_size > MAX_MOOV || ftyp_size > CHUNK {
        return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "mp4: header too large".into()));
    }
    let slice = |ranged: &mut Ranged, start: u64, size: u64| -> Result<Vec<u8>, Failure> {
        if start + size <= head.len() as u64 { Ok(head[start as usize..(start + size) as usize].to_vec()) } else { ranged.exact(start, start + size) }
    };
    let mut demuxer = Demuxer::new();
    let pushed = slice(&mut ranged, ftyp_at, ftyp_size).and_then(|ftyp| {
        let moov = slice(&mut ranged, moov_at, moov_size)?;
        demuxer.push(&ftyp).and_then(|()| demuxer.push(&moov)).map_err(|e| (MEDIA_ERR_SRC_NOT_SUPPORTED, e.to_string()))
    });
    pushed?;
    let table = demuxer.pending_samples();
    if table.is_empty() {
        // Fragmented (the samples are described in later `moof` boxes), or empty.
        return rest(&mut ranged, head);
    }

    // The tracks we play: as `media::demux` picks them.
    let tracks = demuxer.tracks();
    let videos: Vec<_> = tracks.iter().filter(|t| t.kind == TrackKind::Video).collect();
    let video = videos.iter().find_map(|t| {
        let codec = match t.codec() {
            Codec::Vp8 => VideoCodec::Vp8,
            Codec::Vp9 => VideoCodec::Vp9,
            Codec::Avc if crate::sysdec::supports(ExternalCodec::H264) => VideoCodec::H264(Arc::new(t.config()?.data.clone())),
            _ => return None,
        };
        let size = t.entry().and_then(|e| e.video).map_or((t.width, t.height), |v| (u32::from(v.width), u32::from(v.height)));
        Some((t.id, f64::from(t.timescale.max(1)), codec, size))
    });
    if video.is_none() && !videos.is_empty() {
        return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "video codec not supported (vp08 and vp09 in MP4, and avc1 where the system decodes H.264)".into()));
    }
    // The sound track: Opus (its pre-skip taken off the times), else AAC.
    let audio = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio && t.codec() == Codec::Opus)
        .find_map(|t| {
            let head = media::opus_head_from_dops(&t.config()?.data).filter(|h| h.channel_order() == slop_media::opus::ChannelOrder::Vorbis && h.channels <= 8)?;
            let (delay, channels) = (f64::from(head.pre_skip) / 48_000.0, u16::from(head.channels));
            Some((t.id, f64::from(t.timescale.max(1)), AudioInfo { codec: AudioCodec::Opus(head), rate: 48_000, channels, pre_roll: 0.08 }, delay))
        })
        .or_else(|| {
            tracks.iter().filter(|t| t.kind == TrackKind::Audio && t.codec() == Codec::Mp4a).find_map(|t| {
                let (info, _) = media::aac_info(&t.config()?.data)?;
                Some((t.id, f64::from(t.timescale.max(1)), info, 0.0))
            })
        });
    if video.is_none() && audio.is_none() {
        return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "no audio or video track we play".into()));
    }
    let entry = |s: &SampleRef| -> Option<Entry> {
        let (is_video, packet, scale) = match (&video, &audio) {
            (Some((id, scale, ..)), _) if *id == s.track_id => {
                (true, Packet { dts: Some(s.dts as f64 / scale), pts: s.pts.max(0) as f64 / scale, keyframe: s.keyframe, discard: 0.0, data: Vec::new(), codec: None }, *scale)
            }
            (_, Some((id, scale, _, delay))) if *id == s.track_id => (false, Packet { dts: None, pts: s.pts as f64 / scale - delay, keyframe: true, discard: 0.0, data: Vec::new(), codec: None }, *scale),
            _ => return None,
        };
        let end = packet.pts + f64::from(s.duration) / scale;
        Some(Entry { offset: s.offset, size: u64::from(s.size), video: is_video, packet, end, done: false })
    };
    let mut entries: Vec<Entry> = table.iter().filter_map(entry).filter(|e| e.offset + e.size <= total).collect();
    entries.sort_by_key(|e| e.offset);
    if entries.is_empty() {
        return Err((MEDIA_ERR_SRC_NOT_SUPPORTED, "no samples in the file".into()));
    }
    let duration = tracks
        .iter()
        .filter(|t| t.timescale > 0 && t.duration > 0 && t.duration != u64::MAX && t.duration != u64::from(u32::MAX))
        .map(|t| t.duration as f64 / f64::from(t.timescale))
        .fold(0.0, f64::max);
    let duration = if duration > 0.0 { duration } else { entries.iter().map(|e| e.end).fold(0.0, f64::max) };

    let stream = Arc::new(Stream {
        duration,
        video: video.map(|(_, _, codec, size)| (codec, size, FrameStore::new())),
        audio: audio.map(|(_, _, info, _)| (info, FrameStore::new())),
        shared: Mutex::default(),
        stop: AtomicBool::new(false),
    });
    let (download, client, url) = (stream.clone(), client.clone(), ranged.url.clone());
    let spawned = std::thread::Builder::new().name("media stream".into()).spawn(move || {
        let mut ranged = Ranged { client: &client, url, initiator };
        if let Err(failure) = download_samples(&download, &mut ranged, entries, head, total) {
            lock(&download.shared).failure = Some(failure);
        }
    });
    if spawned.is_err() {
        return Err((MEDIA_ERR_NETWORK, "could not start the download".into()));
    }
    Ok(Fetched::Stream(stream))
}

fn whole(body: Vec<u8>) -> Result<Fetched, Failure> {
    if body.len() > media::MAX_MEDIA_BYTES {
        return Err((MEDIA_ERR_NETWORK, "file too large to play".into()));
    }
    media::demux(&body).map(Fetched::Whole)
}

/// The download: fetch the file's samples in file order from where the
/// element plays, a chunk at a time, and put each in its track's store as
/// its bytes come in. `have` is the start of the file, already fetched.
fn download_samples(stream: &Stream, ranged: &mut Ranged, mut entries: Vec<Entry>, have: Vec<u8>, total: u64) -> Result<(), Failure> {
    // The bytes in hand: `carry` starts at file offset `carry_at`; the next
    // request starts at `at`.
    let (mut carry, mut carry_at) = (have, 0u64);
    let mut at = carry.len() as u64;
    let mut remaining = entries.len();
    // The first sample not yet stored, at or after `from` in the file.
    let next_from = |entries: &[Entry], from: u64| -> Option<usize> {
        let i = entries.partition_point(|e| e.offset + e.size <= from);
        entries[i..].iter().position(|e| !e.done).map(|k| i + k)
    };
    loop {
        // Store every sample whose bytes are all in hand.
        let first = entries.partition_point(|e| e.offset < carry_at);
        let reach = carry_at + carry.len() as u64;
        for e in entries[first..].iter_mut().take_while(|e| e.offset + e.size <= reach) {
            if e.done {
                continue;
            }
            let start = (e.offset - carry_at) as usize;
            let mut packet = e.packet.clone();
            packet.data = carry[start..start + e.size as usize].to_vec();
            let store = if e.video { stream.video.as_ref().map(|v| &v.2) } else { stream.audio.as_ref().map(|a| &a.1) };
            if let Some(store) = store {
                store.insert(packet, e.end);
            }
            e.done = true;
            remaining -= 1;
        }
        if stream.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // A seek: carry on from the samples that play there, unless they
        // are in already or about to be.
        let want = lock(&stream.shared).want.take();
        let mut jump = None;
        if let Some(time) = want {
            let key = entries.iter().filter(|e| e.video && e.packet.keyframe && e.packet.pts <= time + 1e-6).max_by(|a, b| a.packet.pts.total_cmp(&b.packet.pts)).map(|e| e.offset);
            let sound = entries.iter().filter(|e| !e.video && e.end > time - 0.25).map(|e| e.offset).min();
            if let Some(needed) = [key, sound].into_iter().flatten().min().and_then(|from| next_from(&entries, from)).map(|i| entries[i].offset)
                && !(carry_at..at + CHUNK).contains(&needed)
            {
                jump = Some(needed);
            }
        }
        // Where to read next: on from here, else (the end of the file is
        // reached, or what follows is in) the first sample still missing.
        let next = match jump.or_else(|| next_from(&entries, carry_at).map(|i| entries[i].offset)) {
            Some(offset) => offset,
            None => match entries.iter().find(|e| !e.done) {
                Some(e) => e.offset,
                None => break,
            },
        };
        if remaining == 0 {
            break;
        }
        if next < carry_at || next > reach + CHUNK {
            // Not in hand, and not close after it: start afresh there.
            carry.clear();
            carry_at = next;
            at = next;
        } else {
            // Drop what is before the next sample needed (a short gap, such
            // as samples of a track we do not play, is read through).
            let drop = next.min(reach) - carry_at;
            carry.drain(..drop as usize);
            carry_at += drop;
        }
        if at >= total {
            return Err((MEDIA_ERR_NETWORK, "the file is shorter than its sample table says".into()));
        }
        match ranged.get(at, (at + CHUNK).min(total))? {
            Part::Range(bytes, _) if !bytes.is_empty() => {
                at += bytes.len() as u64;
                carry.extend_from_slice(&bytes);
            }
            _ => return Err((MEDIA_ERR_NETWORK, "the file ended early".into())),
        }
    }
    for store in stream.video.iter().map(|v| &v.2).chain(stream.audio.iter().map(|a| &a.1)) {
        store.set_ended(true);
    }
    lock(&stream.shared).ended = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn ranges_intersect() {
        assert_eq!(intersect(&[(0.0, 5.0), (8.0, 12.0)], &[(1.0, 9.0), (10.0, 20.0)]), vec![(1.0, 5.0), (8.0, 9.0), (10.0, 12.0)]);
        assert_eq!(intersect(&[(0.0, 5.0)], &[(5.0, 9.0)]), vec![]);
        assert_eq!(intersect(&[], &[(5.0, 9.0)]), vec![]);
    }

    /// A server for one file on 127.0.0.1, answering `Range` requests (or,
    /// with `ranges` off, always the whole file). Returns its address and
    /// the count of requests it has answered.
    fn serve(file: &'static [u8], ranges: bool) -> (Url, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    request.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let range = text.lines().find_map(|l| l.strip_prefix("range: bytes=")).and_then(|r| {
                    let (a, b) = r.trim().split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                counted.fetch_add(1, Ordering::Relaxed);
                let head = match range.filter(|_| ranges) {
                    Some((a, b)) if a < file.len() => {
                        let b = b.min(file.len() - 1);
                        let _ = write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len(), b - a + 1);
                        &file[a..=b]
                    }
                    _ => {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len());
                        file
                    }
                };
                let _ = stream.write_all(head);
            }
        });
        (Url::parse(&format!("http://127.0.0.1:{port}/clip.mp4")).unwrap(), count)
    }

    const CLIP: &[u8] = include_bytes!("../testdata/clip-h264-aac.mp4");

    /// An MP4 on a server with range requests plays as it downloads: the
    /// metadata comes from the `moov` box, the samples chunk by chunk into
    /// growing stores, and at the end everything is there.
    #[test]
    fn an_mp4_is_fetched_in_ranges_into_growing_stores() {
        if !crate::sysdec::use_in_test() {
            eprintln!("no system H.264/AAC decoder: skipped");
            return;
        }
        let (url, requests) = serve(CLIP, true);
        let Ok(Fetched::Stream(stream)) = fetch(&Arc::new(Client::new()), &url, None) else { panic!("not streamed") };
        assert!((stream.duration() - 1.0).abs() < 0.1, "{}", stream.duration());
        let (codec, size, video) = stream.video_track().unwrap();
        assert!(matches!(codec, VideoCodec::H264(_)));
        assert_eq!(size, (64, 48));
        let (info, audio) = stream.audio_track().unwrap();
        assert_eq!((info.rate, info.channels), (44_100, 2));
        let started = std::time::Instant::now();
        while !stream.ended() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(stream.ended() && stream.take_failure().is_none());
        // Every sample, as the whole file demuxed has them.
        let Ok(whole) = media::demux(CLIP) else { panic!("clip does not demux") };
        assert_eq!(video.len(), whole.video.as_ref().unwrap().packets.len());
        assert_eq!(audio.len(), whole.audio.as_ref().unwrap().packets.len());
        assert_eq!(video.times(), whole.video.unwrap().packets.iter().map(|p| p.pts).collect::<Vec<_>>());
        // (The first picture of the clip is shown at 0.08 s: its frames are reordered.)
        let buffered = stream.buffered();
        assert!(buffered.len() == 1 && buffered[0].0 < 0.1 && buffered[0].1 > 0.9, "{buffered:?}");
        // In several requests, not one.
        assert!(requests.load(Ordering::Relaxed) >= 4, "{} requests", requests.load(Ordering::Relaxed));
    }

    /// Without range requests the file comes whole, as before.
    #[test]
    fn a_server_without_ranges_gives_the_whole_file() {
        if !crate::sysdec::use_in_test() {
            return;
        }
        let (url, requests) = serve(CLIP, false);
        let Ok(Fetched::Whole(media)) = fetch(&Arc::new(Client::new()), &url, None) else { panic!("not whole") };
        assert_eq!(media.video.unwrap().packets.len(), 25);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn mixed_content_media_from_https_page_is_blocked() {
        let page = Url::parse("https://example.com/watch").unwrap();
        // A non-loopback IP over http:// cannot be auto-upgraded and must be blocked by Mixed Content Level 2.
        let insecure = Url::parse("http://192.0.2.1/video.mp4").unwrap();
        let err = match fetch(&Arc::new(Client::new()), &insecure, Some(page)) {
            Ok(_) => panic!("mixed content media must not succeed"),
            Err(e) => e,
        };
        assert_eq!(err.0, MEDIA_ERR_NETWORK);
        assert!(err.1.to_ascii_lowercase().contains("mixed"), "expected mixed-content block, got: {}", err.1);
    }
}
