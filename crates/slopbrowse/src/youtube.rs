//! Desktop YouTube card compatibility. See research/youtube/08-hover.md.
//! The site uses an inline video on Home. Some watch responses omit the
//! animated overlay entirely. In that case show public seek thumbnails only
//! while the pointer stays over a recommendation. Never alter the page DOM.
use crate::{
    adblock,
    csp::Csp,
    theme,
    view::{AnimatedPicture, Picture},
};
use slop_html::{Document, NodeId};
use slop_image::Image;
use slop_net::{CacheMode, Client, Destination, Priority, RedirectMode, Request, RequestOptions};
use slop_url::Url;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

pub const ORIGIN: &str = "https://www.youtube.com";
// Expose the site's own feedback layer immediately, including while its
// mouseover handler is waiting for a long script turn. Keep the site's
// colours, clipping and transition. A delayed mouseout can also leave the
// last card lit. Don't override feedback on a keyboard-focused card.
pub const FEEDBACK: &str = "
    ytd-rich-item-renderer .ytLockupViewModelHost:hover > .ytSpecTouchFeedbackShapeTriggerEvents > .ytSpecTouchFeedbackShapeHoverEffect,
    #secondary .ytLockupViewModelHost:hover > .ytSpecTouchFeedbackShapeTriggerEvents > .ytSpecTouchFeedbackShapeHoverEffect {
        opacity: 1; transform: scale(1);
    }
    ytd-rich-item-renderer .ytLockupViewModelHost:not(:hover):not(:focus-within) > .ytSpecTouchFeedbackShapeTriggerEvents.ytSpecTouchFeedbackShapeHovered > .ytSpecTouchFeedbackShapeHoverEffect,
    #secondary .ytLockupViewModelHost:not(:hover):not(:focus-within) > .ytSpecTouchFeedbackShapeTriggerEvents.ytSpecTouchFeedbackShapeHovered > .ytSpecTouchFeedbackShapeHoverEffect {
        opacity: 0; transform: scale(.9);
    }";

const PLAYER: &str = "var ytInitialPlayerResponse = ";
const SCRIPT_END: &str = ";</script>";
const DWELL: Duration = Duration::from_millis(120);
const CACHE_CAPACITY: usize = 24;
const FRAME_MS: u32 = 160;

#[derive(PartialEq, Eq, Debug)]
struct Target {
    node: NodeId,
    video: String,
}

fn target(dom: &Document, hit: NodeId) -> Option<Target> {
    dom.nodes.get(hit)?;
    let link = std::iter::once(hit).chain(dom.ancestors(hit)).find(|&n| dom.element(n).is_some_and(|e| e.is_html("a")))?;
    let anchor = dom.element(link)?;
    if !anchor.attr("class")?.split_ascii_whitespace().any(|c| c == "ytLockupViewModelContentImage") {
        return None;
    }
    let mut params = anchor.attr("href")?.strip_prefix("/watch?v=")?.split('&');
    let video = params.next()?;
    if video.len() != 11
        || !video.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        || params.any(|p| p.starts_with("list="))
    {
        return None;
    }
    let card = dom.ancestors(link).find(|&n| dom.element(n).is_some_and(|e| e.is_html("yt-lockup-view-model")))?;
    if !dom.ancestors(card).any(|n| dom.element(n).is_some_and(|e| e.attr("id") == Some("secondary"))) {
        return None;
    }
    let mut poster = None;
    for n in dom.descendants(card) {
        let Some(e) = dom.element(n) else { continue };
        if e.is_html("animated-thumbnail-overlay-view-model") || e.is_html("video") {
            return None;
        }
        if e.is_html("img")
            && let Some(src) = e.attr("src")
        {
            if src.contains("/an_webp/") {
                return None;
            }
            if dom.is_ancestor_or_self(link, n)
                && (src.starts_with(&format!("https://i.ytimg.com/vi/{video}/"))
                    || src.starts_with(&format!("https://i.ytimg.com/vi_webp/{video}/")))
            {
                poster = Some(n);
            }
        }
    }
    Some(Target { node: poster?, video: video.into() })
}

pub struct Sidebar {
    csp: Csp,
    hover: Option<Target>,
    due: Option<Instant>,
    pending: Option<Arc<AtomicBool>>,
    // Bounded, navigation-local LRU cache (MRU at back), including unavailable storyboards.
    cached: VecDeque<(String, Option<AnimatedPicture>)>,
    playing: Option<Picture>,
}

impl Drop for Sidebar {
    fn drop(&mut self) {
        self.track(None, Instant::now());
    }
}

impl Sidebar {
    pub fn new(url: &Url, csp: Csp) -> Option<Self> {
        if url.origin() != ORIGIN
            || theme::system_prefers_reduced_motion()
            || std::env::var_os("SLOP_YOUTUBE_PREVIEWS").is_some_and(|v| v == "0")
            || adblock::is_images_disabled("www.youtube.com")
        {
            return None;
        }
        Some(Self { csp, hover: None, due: None, pending: None, cached: VecDeque::new(), playing: None })
    }

    pub fn pointer(&mut self, url: &Url, dom: &Document, hit: Option<NodeId>) -> Option<NodeId> {
        let next = hit.filter(|_| url.path() == "/watch").and_then(|n| target(dom, n));
        self.track(next, Instant::now())
    }

    fn track(&mut self, next: Option<Target>, now: Instant) -> Option<NodeId> {
        if self.hover == next {
            return None;
        }
        if let Some(cancelled) = &self.pending {
            cancelled.store(true, Ordering::Relaxed);
        }
        let restore = self.playing.take().and_then(|_| self.hover.as_ref().map(|t| t.node));
        self.due = next.as_ref().map(|_| now + DWELL);
        self.hover = next;
        restore
    }

    pub fn picture(&self) -> Option<(NodeId, &Picture)> {
        Some((self.hover.as_ref()?.node, self.playing.as_ref()?))
    }

    pub fn wait(&self, now: Instant) -> Option<Duration> {
        if self.pending.is_some() {
            return None;
        }
        if let Some(due) = self.due {
            return Some(due.saturating_duration_since(now));
        }
        self.playing.as_ref()?.animation.as_ref()?.next_frame_in(now)
    }

    fn cache_insert(&mut self, video: String, result: Option<AnimatedPicture>) {
        if let Some(pos) = self.cached.iter().position(|(id, _)| id == &video) {
            self.cached.remove(pos);
        }
        while self.cached.len() >= CACHE_CAPACITY {
            self.cached.pop_front();
        }
        self.cached.push_back((video, result));
    }

    pub fn complete(&mut self, video: String, result: Option<AnimatedPicture>) {
        if self.pending.take().is_some_and(|c| !c.load(Ordering::Relaxed)) {
            self.cache_insert(video, result);
            self.due = Some(Instant::now());
        }
    }

    /// The caller rechecks the hit and native overlay before each tick.
    /// At most one fetch can be in flight, even when skipping between cards.
    pub fn tick(&mut self, url: &Url, now: Instant) -> (Option<NodeId>, Option<Fetch>) {
        let Some(t) = &self.hover else { return (None, None) };
        if let Some(pic) = &mut self.playing {
            let frame = pic.animation.as_mut().and_then(|a| a.advance(now));
            return (
                frame.map(|next| {
                    pic.image = next;
                    t.node
                }),
                None,
            );
        }
        if self.pending.is_some() || !self.due.is_some_and(|d| now >= d) {
            return (None, None);
        }
        self.due = None;
        if let Some(pos) = self.cached.iter().position(|(id, _)| id == &t.video) {
            let entry = self.cached.remove(pos).unwrap();
            let next_pic = entry.1.as_ref().map(|anim| {
                let mut pic = Picture::from_arc(anim.frames[0].0.clone());
                pic.animation = Some(anim.restarted());
                pic
            });
            self.cached.push_back(entry);
            if let Some(pic) = next_pic {
                self.playing = Some(pic);
                return (Some(t.node), None);
            }
            return (None, None);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pending = Some(cancelled.clone());
        (None, Some(Fetch { video: t.video.clone(), page: url.clone(), csp: self.csp.clone(), cancelled }))
    }
}

pub struct Fetch {
    pub video: String,
    page: Url,
    csp: Csp,
    cancelled: Arc<AtomicBool>,
}

impl Fetch {
    fn read(&self, client: &Client, url: &Url, dest: Destination, mime: &str, limit: u64) -> Option<Vec<u8>> {
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let options = RequestOptions {
            cache: if matches!(dest, Destination::Image) { CacheMode::Default } else { CacheMode::NoStore },
            redirect: RedirectMode::Error,
            credentials: false,
            priority: Priority::High,
            timeout: Some(Duration::from_secs(4)),
            initiator: Some(self.page.clone()),
            navigation: false,
            destination: dest,
            ..Default::default()
        };
        let res = client.request_streaming(&Request::get(url).with_options(options)).ok()?;
        if res.status != 200 || res.headers.get("content-type")?.split(';').next()?.trim() != mime {
            return None;
        }
        let mut bytes = Vec::new();
        let mut stream = res.take(limit + 1);
        let mut buf = [0; 16384];
        let mut found_player = false;
        while !self.cancelled.load(Ordering::Relaxed) {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return (bytes.len() as u64 <= limit).then_some(bytes);
            }
            let start = bytes.len().saturating_sub(PLAYER.len());
            bytes.extend_from_slice(&buf[..n]);
            // Stop the brokered stream as soon as the player data is
            // complete. No need to download the entire recommendations list.
            if mime == "text/html" {
                let mut tail = &bytes[start..];
                if !found_player {
                    let Some(i) = tail.windows(PLAYER.len()).position(|w| w == PLAYER.as_bytes()) else { continue };
                    found_player = true;
                    tail = &tail[i..];
                }
                if let Some(i) = tail.windows(SCRIPT_END.len()).position(|w| w == SCRIPT_END.as_bytes()) {
                    bytes.truncate(bytes.len() - tail.len() + i + SCRIPT_END.len());
                    return (bytes.len() as u64 <= limit).then_some(bytes);
                }
            }
        }
        None
    }

    pub fn run(&self, client: &Client) -> Option<AnimatedPicture> {
        let watch = Url::parse(&format!("{ORIGIN}/watch?v={}", self.video)).ok()?;
        if !self.csp.allows_connect(&self.page, &watch) {
            return None;
        }
        let html = self.read(client, &watch, Destination::Fetch, "text/html", 4 << 20)?;
        let (url, count) = sheet(std::str::from_utf8(&html).ok()?, &self.video)?;
        if !self.csp.allows_image(&self.page, &url) {
            return None;
        }
        let bytes = self.read(client, &url, Destination::Image, "image/jpeg", 1 << 20)?;
        frames(slop_image::decode(&bytes).ok()?, count)
    }
}

// Read data only. Do not execute scripts, navigate, or start a second player.
// Accept just the known 160x90, 5x5 format and a sheet for this exact video.
fn sheet(html: &str, video: &str) -> Option<(Url, usize)> {
    let (_, body) = html.split_once(PLAYER)?;
    let (json, _) = body.split_once(SCRIPT_END)?;
    let player = crate::wpt::json::parse(json)?;
    if player.get("playabilityStatus")?.get("status")?.as_str()? != "OK"
        || player.get("videoDetails")?.get("videoId")?.as_str()? != video
    {
        return None;
    }
    let spec = player.get("storyboards")?.get("playerStoryboardSpecRenderer")?.get("spec")?.as_str()?;
    let mut fields = spec.split('|');
    let template = fields.next()?;
    let prefix = format!("https://i.ytimg.com/sb/{video}/storyboard3_L$L/$N.jpg?");
    if !template.starts_with(&prefix) || template.contains('#') {
        return None;
    }
    for (level, field) in fields.enumerate() {
        let parts: Vec<_> = field.split('#').collect();
        // The metadata can describe the active image within a padded
        // tile (e.g. 159x90 in an 800x450 JPEG). Validate the physical
        // dimensions of the decoded sheet in frames() before slicing.
        let [w, h, count, "5", "5", interval, "M$M", sig] = parts.as_slice() else { continue };
        if !(1..=160).contains(&w.parse::<u32>().ok()?) || !(1..=90).contains(&h.parse::<u32>().ok()?) {
            continue;
        }
        let count = count.parse::<usize>().ok()?.min(25);
        if count < 2 || interval.parse::<u32>().ok()? == 0 || sig.is_empty() {
            return None;
        }
        let base = template.replace("$L", &level.to_string()).replace("$N", "M0");
        let url = Url::parse(&format!("{base}&sigh={sig}")).ok()?;
        return Some((url, count));
    }
    None
}

fn is_uniform(image: &Image) -> bool {
    let mut min = u8::MAX;
    let mut max = u8::MIN;
    for px in image.rgba.chunks_exact(4).step_by(17) {
        let luma = ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as u8;
        min = min.min(luma);
        max = max.max(luma);
        if max - min >= 16 {
            return false;
        }
    }
    true
}

fn frames(sheet: Image, count: usize) -> Option<AnimatedPicture> {
    if sheet.width != 800 || sheet.height != 450 || !(2..=25).contains(&count) {
        return None;
    }
    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        let mut rgba = Vec::with_capacity(160 * 90 * 4);
        for y in 0..90 {
            let offset = ((i / 5 * 90 + y) * 800 + i % 5 * 160) * 4;
            rgba.extend_from_slice(&sheet.rgba[offset..offset + 160 * 4]);
        }
        frames.push((Arc::new(Image { width: 160, height: 90, rgba }), FRAME_MS));
    }
    if is_uniform(&frames[0].0)
        && let Some(first_distinct) = frames.iter().position(|(img, _)| !is_uniform(img))
    {
        frames.rotate_left(first_distinct);
    }
    Some(AnimatedPicture { frames: Arc::new(frames), loop_count: 0, index: 0, loops_done: 0, frame_started: Instant::now() })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abcdefgh_-1";
    const CARD: &str = r#"<div id="secondary"><yt-lockup-view-model>
      <a class="ytLockupViewModelContentImage" href="/watch?v=abcdefgh_-1&amp;foo=bar">
      <img src="https://i.ytimg.com/vi/abcdefgh_-1/hqdefault.jpg"></a>
      </yt-lockup-view-model></div>"#;
    const HTML: &str = r#"<script>var ytInitialPlayerResponse = {
        "playabilityStatus":{"status":"OK"}, "videoDetails":{"videoId":"abcdefgh_-1"},
        "storyboards":{"playerStoryboardSpecRenderer":{"spec":"https://i.ytimg.com/sb/abcdefgh_-1/storyboard3_L$L/$N.jpg?a=1\u0026b=2|48#27#100#10#10#0#default#abc|160#90#56#5#5#5000#M$M#xyz"}}
    };</script>"#;

    #[test]
    fn only_a_matching_watch_poster_without_a_native_preview() {
        let find = |html: &str| {
            let dom = slop_html::parse(html);
            target(&dom, dom.find_element("img").unwrap())
        };
        assert_eq!(find(CARD).unwrap().video, ID);
        for html in [
            CARD.replace("secondary", "other"),
            CARD.replace("/vi/abcdefgh_-1", "/vi/another_-1"),
            CARD.replace("foo=bar", "list=bar"),
            CARD.replace("/watch?v=", "https://example.org/watch?v="),
            CARD.replace("</a>", "<video></video></a>"),
            CARD.replace("</a>", "</a><animated-thumbnail-overlay-view-model></animated-thumbnail-overlay-view-model>"),
        ] {
            assert!(find(&html).is_none());
        }
    }

    #[test]
    fn sheet_belongs_to_a_playable_video_and_known_grid() {
        let (url, count) = sheet(HTML, ID).unwrap();
        assert_eq!(url.to_string(), "https://i.ytimg.com/sb/abcdefgh_-1/storyboard3_L1/M0.jpg?a=1&b=2&sigh=xyz");
        assert_eq!(count, 25);
        assert!(sheet(&HTML.replace("160#90", "159#90"), ID).is_some());
        assert!(frames(Image { width: 795, height: 450, rgba: vec![] }, 25).is_none());
        assert!(sheet(HTML, "abcdefgh_-2").is_none());
        for html in [
            HTML.replace("i.ytimg.com", "i.ytimg.com.example.org"),
            HTML.replace("OK", "LOGIN_REQUIRED"),
            HTML.replace("#5#5#", "#6#6#"),
            HTML.replace("#56#", "#1#"),
            HTML.replace("storyboard3", "../storyboard3"),
            HTML.replace(";</script>", ""),
        ] {
            assert!(sheet(&html, ID).is_none());
        }
    }

    #[test]
    fn tiles_cross_rows_without_padding_or_overrun() {
        let mut sheet = Image { width: 800, height: 450, rgba: vec![0; 800 * 450 * 4] };
        for (i, p) in sheet.rgba.chunks_exact_mut(4).enumerate() {
            p.fill((i / 800 / 90 * 5 + i % 800 / 160) as u8);
        }
        let anim = frames(sheet, 7).unwrap();
        assert_eq!(anim.frames.len(), 7);
        for (index, (frame, _)) in anim.frames.iter().enumerate() {
            assert_eq!(frame.rgba.len(), 160 * 90 * 4);
            assert!(frame.rgba.iter().all(|&b| b == index as u8));
        }
    }

    #[test]
    fn a_sweep_never_fetches_and_a_late_result_cannot_replace_the_next_card() {
        let mut sidebar = Sidebar { csp: Csp::default(), hover: None, due: None, pending: None, cached: VecDeque::new(), playing: None };
        let url = Url::parse("https://www.youtube.com/watch?v=test").unwrap();
        let now = Instant::now();
        let card = || Some(Target { node: 1, video: ID.to_string() });
        sidebar.track(card(), now);
        sidebar.track(card(), now + DWELL / 2);
        assert_eq!(sidebar.wait(now), Some(DWELL));
        assert!(sidebar.tick(&url, now + DWELL / 2).1.is_none());
        sidebar.track(None, now + DWELL / 2);
        assert_eq!(sidebar.wait(now + DWELL), None);
        sidebar.track(card(), now);
        let job = sidebar.tick(&url, now + DWELL).1.unwrap();
        sidebar.track(Some(Target { node: 2, video: "abcdefgh_-2".into() }), now + DWELL);
        assert!(job.cancelled.load(Ordering::Relaxed));
        assert!(sidebar.tick(&url, now + DWELL * 2).1.is_none());
        sidebar.complete(job.video, None);
        assert!(sidebar.cached.is_empty());
        assert_eq!(sidebar.tick(&url, now + DWELL * 2).1.unwrap().video, "abcdefgh_-2");
    }

    #[test]
    fn uniform_intro_frames_rotate_to_first_distinct_frame() {
        let mut sheet = Image { width: 800, height: 450, rgba: vec![0; 800 * 450 * 4] };
        let paint_tile = |sheet: &mut Image, tile: usize, f: &dyn Fn(usize, usize) -> [u8; 4]| {
            let tx = (tile % 5) * 160;
            let ty = (tile / 5) * 90;
            for y in 0..90 {
                for x in 0..160 {
                    let offset = ((ty + y) * 800 + tx + x) * 4;
                    sheet.rgba[offset..offset + 4].copy_from_slice(&f(x, y));
                }
            }
        };
        // Tile 0: solid black; Tile 1: near-uniform dark grey (luma range < 16).
        paint_tile(&mut sheet, 0, &|_, _| [0, 0, 0, 255]);
        paint_tile(&mut sheet, 1, &|x, _| if x < 80 { [10, 10, 10, 255] } else { [20, 20, 20, 255] });
        // Tile 2: distinct high-contrast frame (marked with R=200 on right half).
        paint_tile(&mut sheet, 2, &|x, _| if x < 80 { [0, 0, 0, 255] } else { [200, 200, 200, 255] });
        // Tile 3: distinct high-contrast frame (marked with R=240 on right half).
        paint_tile(&mut sheet, 3, &|x, _| if x < 80 { [10, 10, 10, 255] } else { [240, 240, 240, 255] });

        let anim = frames(sheet, 4).unwrap();
        assert_eq!(anim.frames.len(), 4);
        assert!(anim.frames.iter().all(|(_, ms)| *ms == FRAME_MS));
        // Rotated left by 2: [tile 2, tile 3, tile 0, tile 1].
        let right_pixel = |idx: usize| anim.frames[idx].0.rgba[100 * 4];
        assert_eq!(right_pixel(0), 200);
        assert_eq!(right_pixel(1), 240);
        assert_eq!(right_pixel(2), 0);
        assert_eq!(right_pixel(3), 20);
    }

    #[test]
    fn lru_cache_replays_revisited_cards_and_evicts_oldest() {
        let make_anim = || {
            let img = Arc::new(Image { width: 160, height: 90, rgba: vec![0; 160 * 90 * 4] });
            AnimatedPicture {
                frames: Arc::new(vec![(img.clone(), FRAME_MS), (img, FRAME_MS)]),
                loop_count: 0,
                index: 0,
                loops_done: 0,
                frame_started: Instant::now(),
            }
        };
        let mut sidebar = Sidebar { csp: Csp::default(), hover: None, due: None, pending: None, cached: VecDeque::new(), playing: None };
        let url = Url::parse("https://www.youtube.com/watch?v=test").unwrap();
        let t0 = Instant::now();

        // Card 1: fetch and cache.
        sidebar.track(Some(Target { node: 1, video: "video_00001".into() }), t0);
        let job1 = sidebar.tick(&url, t0 + DWELL).1.unwrap();
        assert_eq!(job1.video, "video_00001");
        sidebar.complete(job1.video, Some(make_anim()));
        let t1 = Instant::now();
        let (node, fetch) = sidebar.tick(&url, t1);
        assert_eq!(node, Some(1));
        assert!(fetch.is_none());

        // Card 2: fetch and cache.
        sidebar.track(Some(Target { node: 2, video: "video_00002".into() }), t1);
        let job2 = sidebar.tick(&url, t1 + DWELL).1.unwrap();
        assert_eq!(job2.video, "video_00002");
        sidebar.complete(job2.video, Some(make_anim()));
        let t2 = Instant::now();
        assert_eq!(sidebar.tick(&url, t2).0, Some(2));

        // Revisit Card 1: replays from cache with no fetch, and promotes Card 1 to MRU.
        sidebar.track(Some(Target { node: 1, video: "video_00001".into() }), t2);
        let (node, fetch) = sidebar.tick(&url, t2 + DWELL);
        assert_eq!(node, Some(1));
        assert!(fetch.is_none());

        // Fill remaining capacity + 1 more so the LRU entry ("video_00002") is evicted,
        // while promoted "video_00001" remains cached.
        for i in 3..=(CACHE_CAPACITY + 1) {
            sidebar.cache_insert(format!("video_{i:05}"), None);
        }
        assert_eq!(sidebar.cached.len(), CACHE_CAPACITY);
        assert!(sidebar.cached.iter().any(|(id, _)| id == "video_00001"));
        assert!(!sidebar.cached.iter().any(|(id, _)| id == "video_00002"));
    }
}
