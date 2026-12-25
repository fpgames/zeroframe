use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, CursorSpeed, DisplayInfo, FrameGate, LumaGrid,
    MouseButton, PlatformCapabilities, Point, Rect, TargetWindow, UiElement,
};
use image::{ImageBuffer, Rgb, codecs::jpeg::JpegEncoder};

use crate::{DesktopPlatform, PlatformError, Result, resolve_target_window};

/// Deterministic in-memory mock platform simulating a game window for tests & offline benchmarks.
pub struct MockPlatform {
    seq: AtomicU64,
    state: Mutex<MockState>,
}

struct MockState {
    cursor: Point,
    screen_luma: u8,
    gate: FrameGate,
    pub events: Vec<String>,
    pub alive_pid: bool,
    pub frozen: bool,
    pub windows: Vec<TargetWindow>,
    pub minimized: Vec<TargetWindow>,
    /// Draw a band that moves on every frame, like an animated title screen.
    animated: bool,
    /// Process with keyboard focus; `None` means the window marked `is_focused`.
    front_pid: Option<u32>,
    /// `focus_window` fails and changes nothing, like Windows refusing `SetForegroundWindow`.
    refuse_focus: bool,
    /// Another app's window lying on top of this area.
    cover: Option<(Rect, u64, u32)>,
    /// A click shows its effect only this long after it was sent.
    effect_delay_ms: u64,
    /// Effects of clicks not shown yet: when, and the brightness change.
    pending_effects: Vec<(std::time::Instant, u8)>,
    /// A rectangle drawn over the picture with this brightness (a popup).
    patch: Option<(Rect, u8)>,
    /// Clicks change only this area (a calculator's display), drawn with `effect_luma`.
    effect_area: Option<Rect>,
    effect_luma: u8,
    /// Drawn over the picture once a click has shown its effect (a list it opens).
    layer: Vec<(Rect, u8)>,
    layer_open: bool,
    /// A button: its area, and its brightness at rest and with the pointer on it.
    button: Option<(Rect, u8, u8)>,
    /// Where the last click left the pointer, as the app sees it.
    pointer: Option<Point>,
    /// Every input action fails with `PlatformError::PermissionDenied`, like an elevated Windows game.
    permission_denied: Option<String>,
    /// Ignore background input (no visual reaction), while still reacting to foreground input
    /// (simulates RawInput / DirectInput games like Unity retail builds without a connector).
    ignore_background: bool,
}

impl MockState {
    /// A click changes the screen, at once or after the effect delay.
    fn clicked(&mut self, at: Point) {
        self.pointer = Some(at);
        if self.frozen {
            return;
        }
        if self.effect_delay_ms == 0 {
            self.show_effect(23);
        } else {
            let due = std::time::Instant::now() + std::time::Duration::from_millis(self.effect_delay_ms);
            self.pending_effects.push((due, 23));
        }
    }

    fn show_effect(&mut self, delta: u8) {
        if !self.layer.is_empty() {
            self.layer_open = true;
        } else if self.effect_area.is_some() {
            self.effect_luma = self.effect_luma.wrapping_add(delta);
        } else {
            self.screen_luma = self.screen_luma.wrapping_add(delta);
        }
    }

    fn show_due_effects(&mut self) {
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        self.pending_effects.retain(|&(at, d)| {
            if at <= now {
                due.push(d);
                false
            } else {
                true
            }
        });
        for d in due {
            self.show_effect(d);
        }
    }
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl MockPlatform {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            state: Mutex::new(MockState {
                cursor: Point::new(640.0, 360.0),
                screen_luma: 32,
                gate: FrameGate::default(),
                events: Vec::new(),
                alive_pid: true,
                frozen: false,
                windows: vec![Self::window(1001, 4242, "DemoGame - BlackBox Test Window")],
                minimized: Vec::new(),
                animated: false,
                front_pid: None,
                refuse_focus: false,
                cover: None,
                effect_delay_ms: 0,
                pending_effects: Vec::new(),
                patch: None,
                effect_area: None,
                effect_luma: 60,
                layer: Vec::new(),
                layer_open: false,
                button: None,
                pointer: None,
                permission_denied: None,
                ignore_background: false,
            }),
        }
    }

    /// A 1280x720 `DemoGame` window with the given identity.
    pub fn window(window_id: u64, pid: u32, title: &str) -> TargetWindow {
        TargetWindow {
            window_id,
            pid,
            app_name: "DemoGame".into(),
            title: title.into(),
            bounds: Rect::new(0.0, 0.0, 1280.0, 720.0),
            scale_factor: 1.0,
            is_focused: true,
            is_minimized: false,
        }
    }

    pub fn set_windows(&self, windows: Vec<TargetWindow>) {
        self.state.lock().unwrap().windows = windows;
    }

    pub fn set_minimized_windows(&self, windows: Vec<TargetWindow>) {
        self.state.lock().unwrap().minimized = windows;
    }

    pub fn recorded_events(&self) -> Vec<String> {
        self.state.lock().unwrap().events.clone()
    }

    pub fn set_alive(&self, alive: bool) {
        self.state.lock().unwrap().alive_pid = alive;
    }

    pub fn set_frozen(&self, frozen: bool) {
        self.state.lock().unwrap().frozen = frozen;
    }

    /// Simulate a RawInput / DirectInput game that silently ignores background window messages
    /// while still reacting normally to foreground HID input.
    pub fn set_ignore_background(&self, ignore: bool) {
        self.state.lock().unwrap().ignore_background = ignore;
    }

    pub fn bump_scene(&self, luma: u8) {
        self.state.lock().unwrap().screen_luma = luma;
    }

    /// Keep a band across the top of the screen moving on every frame, input or not.
    pub fn set_animated(&self, animated: bool) {
        self.state.lock().unwrap().animated = animated;
    }

    /// Give keyboard focus to another process (e.g. the user's chat app).
    pub fn set_front_pid(&self, pid: Option<u32>) {
        self.state.lock().unwrap().front_pid = pid;
    }

    /// Make `focus_window` fail without changing which app is in front.
    pub fn set_refuse_focus(&self, refuse: bool) {
        self.state.lock().unwrap().refuse_focus = refuse;
    }

    /// Put another app's window `(window_id, pid)` over `area`.
    pub fn set_cover(&self, cover: Option<(Rect, u64, u32)>) {
        self.state.lock().unwrap().cover = cover;
    }

    /// Show the effect of a click only `ms` after it was sent, like a real app redrawing.
    pub fn set_effect_delay_ms(&self, ms: u64) {
        self.state.lock().unwrap().effect_delay_ms = ms;
    }

    /// Clicks change only `area` (window points), like a calculator's display, not the whole
    /// picture.
    pub fn set_effect_area(&self, area: Option<Rect>) {
        self.state.lock().unwrap().effect_area = area;
    }

    /// A click opens a list or panel drawn from these rectangles (window points, brightness), in
    /// order, instead of changing the whole picture.
    pub fn set_layer(&self, layer: Vec<(Rect, u8)>) {
        self.state.lock().unwrap().layer = layer;
    }

    /// Draw a button (window points) that lights up from `rest` to `hover` while the pointer is on
    /// it.
    pub fn set_button(&self, area: Rect, rest: u8, hover: u8) {
        self.state.lock().unwrap().button = Some((area, rest, hover));
    }

    /// Draw a rectangle (window points) of this brightness over the picture, like a popup.
    pub fn set_patch(&self, patch: Option<(Rect, u8)>) {
        self.state.lock().unwrap().patch = patch;
    }

    pub fn set_permission_denied(&self, reason: Option<String>) {
        self.state.lock().unwrap().permission_denied = reason;
    }

    /// Give the target window a new size, as when the user drags its border; the picture is
    /// laid out anew, at once or after the effect delay.
    pub fn resize_window(&self, width: f64, height: f64) {
        let mut st = self.state.lock().unwrap();
        if let Some(w) = st.windows.first_mut() {
            w.bounds.width = width;
            w.bounds.height = height;
        }
        if st.effect_delay_ms == 0 {
            st.show_effect(41);
        } else {
            let due = std::time::Instant::now() + std::time::Duration::from_millis(st.effect_delay_ms);
            st.pending_effects.push((due, 41));
        }
    }
}

fn encode_frame_jpeg(
    w: u32,
    h: u32,
    luma: u8,
    quality: u8,
    band_phase: Option<u64>,
    areas: &[(Rect, u8)],
    window: Rect,
) -> (Vec<u8>, LumaGrid) {
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(w, h, Rgb([luma, luma.saturating_add(10), luma]));
    for &(r, v) in areas {
        let (sx, sy) = (w as f64 / window.width.max(1.0), h as f64 / window.height.max(1.0));
        let (x0, y0) = ((r.x * sx).max(0.0) as u32, (r.y * sy).max(0.0) as u32);
        let (x1, y1) = ((((r.x + r.width) * sx) as u32).min(w), (((r.y + r.height) * sy) as u32).min(h));
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
    }
    if let Some(phase) = band_phase {
        for y in 0..h / 5 {
            for x in 0..w {
                let v = (((x as u64 + phase * 37) / 20 % 2) * 180 + 40) as u8;
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
    }
    let grid = LumaGrid::from_rgb(img.as_raw(), w, h);
    let mut buf = Vec::with_capacity(8192);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    let _ = enc.encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8);
    (buf, grid)
}

#[async_trait]
impl DesktopPlatform for MockPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            os: "mock".into(),
            arch: std::env::consts::ARCH.into(),
            screen_capture_granted: true,
            accessibility_granted: true,
            hot_stream_active: true,
            supports_relative_mouse: true,
            supports_scancode_input: true,
            supports_background_uia: true,
            supports_background_input: true,
            notes: vec!["In-memory deterministic MockPlatform".into()],
        }
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        Ok(vec![DisplayInfo {
            id: 1,
            name: "MockDisplay-1280x720".into(),
            bounds: Rect::new(0.0, 0.0, 1280.0, 720.0),
            scale_factor: 1.0,
            is_primary: true,
        }])
    }

    fn list_windows(&self) -> Result<Vec<TargetWindow>> {
        Ok(self.state.lock().unwrap().windows.clone())
    }

    fn list_minimized_windows(&self) -> Result<Vec<TargetWindow>> {
        Ok(self.state.lock().unwrap().minimized.clone())
    }

    async fn restore_window_quietly(&self, win: &TargetWindow) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.minimized.retain(|w| w.window_id != win.window_id);
        st.windows.push(TargetWindow {
            is_minimized: false,
            is_focused: false,
            ..win.clone()
        });
        st.events.push(format!("restore win={}", win.window_id));
        Ok(())
    }

    async fn background_input(&self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        if !st.ignore_background {
            if let BackgroundInput::Click { at, .. } = input {
                // A share of the window's width and height.
                st.clicked(Point::new(win.bounds.x + at.x * win.bounds.width, win.bounds.y + at.y * win.bounds.height));
            } else if !st.frozen && !matches!(input, BackgroundInput::Move { .. }) {
                st.screen_luma = st.screen_luma.wrapping_add(23);
            }
        }
        st.events.push(format!("bg win={} {input:?}", win.window_id));
        Ok(())
    }

    fn is_pid_alive(&self, _pid: u32) -> bool {
        self.state.lock().unwrap().alive_pid
    }

    async fn capture(
        &self,
        target: &CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CapturedFrame> {
        let window = match resolve_target_window(self, target)? {
            Some(w) => Some(w),
            None => self.state.lock().unwrap().windows.first().cloned(),
        };
        let w = max_width.clamp(320, 1280);
        let h = (w * 9 / 16).max(180);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let mut st = self.state.lock().unwrap();
        st.show_due_effects();
        let phase = st.animated.then_some(seq);
        let bounds = window.as_ref().map(|w| w.bounds).unwrap_or(Rect::new(0.0, 0.0, 1280.0, 720.0));
        let button = st.button.map(|(area, rest, hover)| {
            let on = st.pointer.is_some_and(|p| {
                (area.x..area.x + area.width).contains(&p.x) && (area.y..area.y + area.height).contains(&p.y)
            });
            (area, if on { hover } else { rest })
        });
        let effect = st.effect_area.map(|a| (a, st.effect_luma));
        let areas: Vec<(Rect, u8)> = button.into_iter().chain(effect).chain(st.patch).collect();
        let layer = if st.layer_open { st.layer.as_slice() } else { &[] };
        let areas: Vec<(Rect, u8)> = areas.into_iter().chain(layer.iter().copied()).collect();
        let (jpeg, luma) = encode_frame_jpeg(w, h, st.screen_luma, jpeg_quality, phase, &areas, bounds);
        let dirty = st.gate.feed(luma.clone(), w, h);

        Ok(CapturedFrame {
            seq,
            timestamp_ms: ts,
            width: w,
            height: h,
            jpeg,
            luma,
            mapping: CaptureMapping::full_display(
                bounds,
                bounds.width.max(1.0) as u32,
                bounds.height.max(1.0) as u32,
                w,
                h,
                1.0,
            ),
            dirty_rect: dirty,
            window,
        })
    }

    fn cursor_position(&self) -> Result<Point> {
        Ok(self.state.lock().unwrap().cursor)
    }

    async fn move_mouse(&self, to: Point, _speed: CursorSpeed) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.cursor = to;
        st.events.push(format!("move {:.0} {:.0}", to.x, to.y));
        Ok(())
    }

    async fn move_mouse_relative(&self, dx: f64, dy: f64, steps: u16) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.cursor.x += dx;
        st.cursor.y += dy;
        if !st.frozen {
            st.screen_luma = st.screen_luma.wrapping_add(17);
        }
        st.events
            .push(format!("move_rel {:.0} {:.0} steps={steps}", dx, dy));
        Ok(())
    }

    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        _speed: CursorSpeed,
    ) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.cursor = at;
        st.clicked(at);
        st.events
            .push(format!("click {:?}x{} {:.0} {:.0}", button, count, at.x, at.y));
        Ok(())
    }

    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        _speed: CursorSpeed,
    ) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.cursor = to;
        if !st.frozen {
            st.screen_luma = st.screen_luma.wrapping_add(19);
        }
        st.events.push(format!(
            "drag {:.0},{:.0}->{:.0},{:.0} {}ms",
            from.x, from.y, to.x, to.y, duration_ms
        ));
        Ok(())
    }

    async fn scroll(&self, dx: i32, dy: i32, at: Option<Point>) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        if let Some(p) = at {
            st.cursor = p;
        }
        if !st.frozen {
            st.screen_luma = st.screen_luma.wrapping_add(11);
        }
        st.events.push(format!("scroll dx={dx} dy={dy}"));
        Ok(())
    }

    async fn type_text(&self, text: &str, _interval_us: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        if !st.frozen {
            st.screen_luma = st.screen_luma.wrapping_add(29);
        }
        st.events.push(format!("type {:?}", text));
        Ok(())
    }

    async fn key_down(&self, key: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.events.push(format!("key_down {key}"));
        Ok(())
    }

    async fn key_up(&self, key: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.events.push(format!("key_up {key}"));
        Ok(())
    }

    async fn press_keys(&self, keys: &[String], hold_ms: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        if !st.frozen {
            st.screen_luma = st.screen_luma.wrapping_add(31);
        }
        st.events
            .push(format!("press {} hold={}ms", keys.join("+"), hold_ms));
        Ok(())
    }

    fn foreground_pid(&self) -> Option<u32> {
        let st = self.state.lock().unwrap();
        st.front_pid
            .or_else(|| st.windows.iter().find(|w| w.is_focused).map(|w| w.pid))
    }

    fn foreground_window(&self) -> Option<(u64, u32)> {
        let st = self.state.lock().unwrap();
        if let Some(pid) = st.front_pid {
            let id = st
                .windows
                .iter()
                .find(|w| w.pid == pid)
                .map_or(pid as u64, |w| w.window_id);
            return Some((id, pid));
        }
        st.windows
            .iter()
            .find(|w| w.is_focused)
            .map(|w| (w.window_id, w.pid))
    }

    fn window_at(&self, at: Point) -> Result<Option<(u64, u32)>> {
        let st = self.state.lock().unwrap();
        if let Some((area, id, pid)) = st.cover
            && area.contains(at)
        {
            return Ok(Some((id, pid)));
        }
        Ok(st
            .windows
            .iter()
            .find(|w| w.bounds.contains(at))
            .map(|w| (w.window_id, w.pid)))
    }

    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(reason) = st.permission_denied.clone() {
            return Err(PlatformError::PermissionDenied(reason));
        }
        st.events.push(format!("focus win={window_id} pid={pid}"));
        if st.refuse_focus {
            return Err(crate::PlatformError::InputFailed(format!(
                "refused to bring window_id={window_id} to the front"
            )));
        }
        if st.front_pid.is_some() {
            st.front_pid = Some(pid);
        } else {
            for w in &mut st.windows {
                w.is_focused = w.window_id == window_id;
            }
        }
        Ok(())
    }

    async fn inspect_ui(
        &self,
        _target: &CaptureTarget,
        _at: Option<Point>,
    ) -> Result<Vec<UiElement>> {
        Ok(vec![UiElement {
            id: 1,
            role: "AXButton".into(),
            label: "Start Game".into(),
            value: None,
            bounds: Rect::new(540.0, 500.0, 200.0, 60.0),
            enabled: true,
            focused: false,
        }])
    }
}
