//! The viewer UI: full-screen image area plus a thumbnail column on the left.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Align2, Color32, FontId, Key, Rect, Sense, TextureHandle, TextureOptions,
    ViewportCommand,
};

use crate::source::{self, Page};
use crate::video::Player;
use crate::worker::{Output, Workers};

const SIDEBAR_WIDTH: f32 = 190.0;
const THUMB_BOX: f32 = 140.0;
const LABEL_HEIGHT: f32 = 20.0;
const ROW_PADDING: f32 = 8.0;
const ROW_HEIGHT: f32 = THUMB_BOX + LABEL_HEIGHT + ROW_PADDING * 2.0;
/// How many pages either side of the current one are kept decoded on the GPU.
const KEEP_RADIUS: usize = 2;
/// Height of the video controls bar.
const CONTROLS_HEIGHT: f32 = 52.0;
/// Seconds of mouse stillness before the video controls hide during playback.
const CONTROLS_TIMEOUT: f32 = 2.0;
/// Shift + ←/→ jumps this many seconds in a video.
const SEEK_STEP: f64 = 10.0;
/// Seconds a notice such as "Muted" stays on screen.
const NOTICE_TIME: f32 = 1.5;

const TEXTURE_OPTIONS: TextureOptions = TextureOptions {
    magnification: egui::TextureFilter::Linear,
    minification: egui::TextureFilter::Linear,
    wrap_mode: egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: Some(egui::TextureFilter::Linear),
};

enum Thumb {
    NotRequested,
    Pending,
    /// The texture, and whether the page is an animated image.
    Ready(TextureHandle, bool),
    Failed,
}

/// A decoded page uploaded to the GPU.
struct Loaded {
    frames: Vec<(TextureHandle, Duration)>,
    original_size: [u32; 2],
}

enum Slot {
    Loaded(Loaded),
    Failed(String),
}

struct Animation {
    index: usize,
    frame: usize,
    frame_started: Instant,
}

pub struct LiteView {
    /// The folder being viewed; `None` on the start screen.
    folder: Option<PathBuf>,
    pages: Arc<Vec<Page>>,
    workers: Workers,
    current: usize,
    cache: HashMap<usize, Slot>,
    thumbs: Vec<Thumb>,
    anim: Animation,
    show_sidebar: bool,
    scroll_to_current: bool,
    last_wheel_nav: Instant,
    /// Set by the context menu or the O key; the dialog opens once the frame is drawn.
    pick_folder_requested: bool,
    /// Whether the right-click menu was open last frame (Esc then closes it instead of quitting).
    menu_open: bool,
    /// The player for the current page, when it is a video (or why it failed to open).
    video: Option<(usize, Result<Player, String>)>,
    /// Z mode: images taller than wide fill the screen width and scroll vertically.
    fit_width: bool,
    /// How far down the current image is scrolled in fit-width mode, in points.
    scroll_y: f32,
    /// Per page: whether it is animated (a video, or an animated GIF/PNG/WebP).
    /// `None` until a GIF, PNG or WebP has been checked.
    animated: Vec<Option<bool>>,
    /// A mode: the thumbnail column lists only animated pages.
    animated_only: bool,
    /// Whether the unchecked pages have been sent off to be checked.
    classify_requested: bool,
    /// The page at the top of the thumbnail column, and how far it is scrolled past.
    /// Kept so the column stays put when the list changes under it.
    sidebar_anchor: Option<(usize, f32)>,
    /// The list the column showed last frame (filtered?, row count).
    sidebar_shown: (bool, usize),
    /// M: sound is off. Applies to every video until toggled again.
    muted: bool,
    /// A short message shown at the top of the screen, and when it appeared.
    notice: Option<(&'static str, Instant)>,
}

/// What is known up front about whether each page is animated.
fn initial_animated(pages: &[Page]) -> Vec<Option<bool>> {
    pages
        .iter()
        .map(|p| {
            if p.video_path().is_some() {
                return Some(true);
            }
            let ext = std::path::Path::new(p.file_name())
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "gif" | "png" | "apng" | "webp" => None,
                _ => Some(false),
            }
        })
        .collect()
}

impl LiteView {
    /// `folder: None` starts on the small start screen with a Load Folder button.
    pub fn new(cc: &eframe::CreationContext<'_>, folder: Option<PathBuf>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let pages = Arc::new(folder.as_deref().map(source::scan).unwrap_or_default());
        let mut app = LiteView {
            workers: Workers::new(pages.clone(), cc.egui_ctx.clone()),
            thumbs: (0..pages.len()).map(|_| Thumb::NotRequested).collect(),
            animated: initial_animated(&pages),
            pages,
            folder,
            current: 0,
            cache: HashMap::new(),
            anim: Animation {
                index: usize::MAX,
                frame: 0,
                frame_started: Instant::now(),
            },
            show_sidebar: true,
            scroll_to_current: true,
            last_wheel_nav: Instant::now(),
            pick_folder_requested: false,
            menu_open: false,
            video: None,
            fit_width: false,
            scroll_y: 0.0,
            animated_only: false,
            classify_requested: false,
            sidebar_anchor: None,
            sidebar_shown: (false, 0),
            muted: false,
            notice: None,
        };
        app.go_to(&cc.egui_ctx, 0);
        app
    }

    fn open_folder(&mut self, ctx: &egui::Context, folder: PathBuf) {
        let pages = Arc::new(source::scan(&folder));
        // Dropping the old pool shuts its threads down.
        self.workers = Workers::new(pages.clone(), ctx.clone());
        self.thumbs = (0..pages.len()).map(|_| Thumb::NotRequested).collect();
        self.animated = initial_animated(&pages);
        self.classify_requested = false;
        self.sidebar_anchor = None;
        self.pages = pages;
        if self.folder.is_none() {
            // Leaving the start screen: switch from the small window to full screen.
            ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
        }
        self.folder = Some(folder);
        self.scroll_y = 0.0;
        self.cache.clear();
        self.video = None;
        self.anim.index = usize::MAX;
        self.current = 0;
        self.go_to(ctx, 0);
        if self.animated_only {
            self.request_classify();
            // Start on the first animated page.
            if let Some(&first) = self.sidebar_rows().first() {
                self.go_to(ctx, first);
            }
        }
    }

    /// M: mute or unmute, if what is showing has sound; otherwise do nothing.
    fn toggle_mute(&mut self) {
        let muted = !self.muted;
        let Some(player) = self.player_mut() else { return };
        if !player.has_audio() {
            return;
        }
        player.set_muted(muted);
        self.muted = muted;
        self.notice = Some((if muted { "Muted" } else { "Sound on" }, Instant::now()));
    }

    /// The pages listed in the thumbnail column, in order.
    fn sidebar_rows(&self) -> Vec<usize> {
        if self.animated_only {
            (0..self.pages.len())
                .filter(|&i| self.animated[i] == Some(true))
                .collect()
        } else {
            (0..self.pages.len()).collect()
        }
    }

    /// A: show only animated pages in the thumbnail column, or everything again.
    /// The column keeps its place (see `sidebar_anchor`).
    fn toggle_animated_only(&mut self) {
        self.animated_only = !self.animated_only;
        if self.animated_only {
            self.request_classify();
        }
    }

    /// Check every page whose animated-ness isn't known yet, nearest the current page first.
    fn request_classify(&mut self) {
        if self.classify_requested {
            return;
        }
        self.classify_requested = true;
        let cur = self.current;
        let mut todo: Vec<usize> = (0..self.pages.len())
            .filter(|&i| self.animated[i].is_none())
            .collect();
        // The worker takes from the end, so put the nearest last.
        todo.sort_by_key(|&i| std::cmp::Reverse(i.abs_diff(cur)));
        self.workers.request_classify(&todo);
    }

    /// The page `steps` rows after (or before, if negative) the current one in the
    /// thumbnail column's list. `None` when there is nowhere to go.
    fn step(&self, steps: isize) -> Option<usize> {
        let rows = self.sidebar_rows();
        let cur = self.current;
        if steps > 0 {
            let after = rows.partition_point(|&p| p <= cur);
            if after == rows.len() {
                return None;
            }
            Some(rows[(after + steps as usize - 1).min(rows.len() - 1)])
        } else {
            let before = rows.partition_point(|&p| p < cur);
            if before == 0 {
                return None;
            }
            Some(rows[before.saturating_sub(steps.unsigned_abs())])
        }
    }

    /// Ask the user for a new folder and switch to it (no-op if they cancel).
    fn pick_folder(&mut self, ctx: &egui::Context) {
        let mut dialog =
            rfd::FileDialog::new().set_title("LiteView — choose a folder of images and videos");
        if let Some(folder) = &self.folder {
            dialog = dialog.set_directory(folder);
        }
        if let Some(folder) = dialog.pick_folder() {
            self.open_folder(ctx, folder);
        }
    }

    fn go_to(&mut self, ctx: &egui::Context, index: usize) {
        let n = self.pages.len();
        if n == 0 {
            let title = match &self.folder {
                Some(f) => format!("LiteView — {}", f.display()),
                None => "LiteView".to_owned(),
            };
            ctx.send_viewport_cmd(ViewportCommand::Title(title));
            return;
        }
        let index = index.min(n - 1);
        if index != self.current {
            self.scroll_to_current = true;
            // Each image starts at the top in fit-width mode.
            self.scroll_y = 0.0;
        }
        self.current = index;
        // Leaving a video stops it; coming back starts it from the beginning.
        if self.video.as_ref().is_some_and(|(i, _)| *i != index) {
            self.video = None;
        }

        // Free pages that are far away, then queue the current page and its neighbours.
        self.cache.retain(|&i, _| i.abs_diff(index) <= KEEP_RADIUS);
        let mut wanted = vec![index];
        for d in 1..=KEEP_RADIUS {
            if index + d < n {
                wanted.push(index + d);
            }
            if let Some(i) = index.checked_sub(d) {
                wanted.push(i);
            }
        }
        wanted.retain(|&i| !self.cache.contains_key(&i) && self.pages[i].video_path().is_none());
        self.workers.request_full(&wanted);

        ctx.send_viewport_cmd(ViewportCommand::Title(format!(
            "LiteView — {} ({}/{})",
            self.pages[index].display_name,
            index + 1,
            n
        )));
    }

    fn receive_results(&mut self, ctx: &egui::Context) {
        while let Ok(out) = self.workers.results.try_recv() {
            match out {
                Output::Full { index, result } => {
                    if index.abs_diff(self.current) > KEEP_RADIUS || self.cache.contains_key(&index)
                    {
                        continue;
                    }
                    let slot = match result {
                        Ok(decoded) => Slot::Loaded(Loaded {
                            original_size: decoded.original_size,
                            frames: decoded
                                .frames
                                .into_iter()
                                .enumerate()
                                .map(|(f, frame)| {
                                    let tex = ctx.load_texture(
                                        format!("page-{index}-{f}"),
                                        frame.image,
                                        TEXTURE_OPTIONS,
                                    );
                                    (tex, frame.delay)
                                })
                                .collect(),
                        }),
                        Err(e) => Slot::Failed(e),
                    };
                    self.cache.insert(index, slot);
                }
                Output::Thumb {
                    index,
                    result,
                    animated,
                } => {
                    if self.pages.get(index).is_some_and(|p| p.video_path().is_none()) {
                        self.animated[index] = Some(animated);
                    }
                    if let Some(t) = self.thumbs.get_mut(index) {
                        *t = match result {
                            Ok(img) => Thumb::Ready(
                                ctx.load_texture(format!("thumb-{index}"), img, TEXTURE_OPTIONS),
                                animated,
                            ),
                            Err(_) => Thumb::Failed,
                        };
                    }
                }
                Output::Animated { index, animated } => {
                    if let Some(a) = self.animated.get_mut(index) {
                        *a = Some(animated);
                    }
                }
            }
        }
    }

    /// The player for the current page, if it is a video that opened successfully.
    fn player_mut(&mut self) -> Option<&mut Player> {
        match &mut self.video {
            Some((i, Ok(p))) if *i == self.current => Some(p),
            _ => None,
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let n = self.pages.len();
        let (next, prev, first, last, pg_down, pg_up, esc, tab, f11, open) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::Home),
                i.key_pressed(Key::End),
                i.key_pressed(Key::PageDown),
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::Tab),
                i.key_pressed(Key::F11),
                i.key_pressed(Key::O) || i.key_pressed(Key::L),
            )
        });
        if esc && !self.menu_open {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        let (space, mute, shift) = ctx.input(|i| {
            (
                i.key_pressed(Key::Space),
                i.key_pressed(Key::M),
                i.modifiers.shift,
            )
        });
        if mute {
            self.toggle_mute();
        }
        if let Some(player) = self.player_mut() {
            if space {
                player.toggle_pause();
            }
            if shift && (next || prev) {
                player.seek_relative(if next { SEEK_STEP } else { -SEEK_STEP });
                return;
            }
        }
        if tab {
            self.show_sidebar = !self.show_sidebar;
            self.scroll_to_current = true;
        }
        if f11 {
            let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(!fs));
        }
        if open {
            self.pick_folder_requested = true;
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::Z)) {
            self.fit_width = !self.fit_width;
            self.scroll_y = 0.0;
        }
        if ctx.input(|i| i.key_pressed(Key::A)) {
            self.toggle_animated_only();
        }
        if n == 0 {
            return;
        }
        // Moves follow the thumbnail column, so with the filter on they skip still images.
        let target = if next {
            self.step(1)
        } else if prev {
            self.step(-1)
        } else if first {
            self.sidebar_rows().first().copied()
        } else if last {
            self.sidebar_rows().last().copied()
        } else if pg_down {
            self.step(10)
        } else if pg_up {
            self.step(-10)
        } else {
            None
        };
        if let Some(t) = target {
            if t != self.current {
                self.go_to(ctx, t);
            }
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        let mut clicked = None;
        egui::SidePanel::left("thumbnails")
            .resizable(false)
            .exact_width(SIDEBAR_WIDTH)
            .frame(egui::Frame::new().fill(Color32::from_gray(24)))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                let rows = self.sidebar_rows();
                if self.animated_only {
                    let checking = self.animated.iter().any(|a| a.is_none());
                    self.filter_header(ui, rows.is_empty(), checking);
                }
                let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
                let shown = (self.animated_only, rows.len());
                if self.scroll_to_current {
                    let view_h = ui.available_height();
                    let row = rows.partition_point(|&p| p < self.current);
                    let y = row as f32 * ROW_HEIGHT - (view_h - ROW_HEIGHT) / 2.0;
                    area = area.vertical_scroll_offset(y.max(0.0));
                    self.scroll_to_current = false;
                } else if shown != self.sidebar_shown {
                    // The list changed (filter toggled, or more pages found to be animated):
                    // keep the page that was at the top where it was. If it is no longer
                    // listed, the next listed page after it takes its place.
                    if let Some((page, past)) = self.sidebar_anchor {
                        let row = rows.partition_point(|&p| p < page);
                        let past = if rows.get(row) == Some(&page) { past } else { 0.0 };
                        area = area.vertical_scroll_offset(row as f32 * ROW_HEIGHT + past);
                    }
                }
                self.sidebar_shown = shown;
                let out = area.show_rows(ui, ROW_HEIGHT, rows.len(), |ui, range| {
                    for i in range.map(|r| rows[r]) {
                        let width = ui.available_width();
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
                        let selected = i == self.current;
                        if selected || resp.hovered() {
                            let fill = if selected {
                                Color32::from_rgb(40, 90, 160)
                            } else {
                                Color32::from_gray(45)
                            };
                            ui.painter().rect_filled(rect.shrink(3.0), 4.0, fill);
                        }

                        let thumb_rect = Rect::from_center_size(
                            pos2(rect.center().x, rect.top() + ROW_PADDING + THUMB_BOX / 2.0),
                            vec2(THUMB_BOX, THUMB_BOX),
                        );
                        match &self.thumbs[i] {
                            Thumb::Ready(tex, animated) => {
                                let r = fit_rect(tex.size_vec2(), thumb_rect, false);
                                ui.painter().image(tex.id(), r, unit_uv(), Color32::WHITE);
                                if *animated {
                                    paint_animated_badge(ui.painter(), thumb_rect);
                                }
                            }
                            Thumb::NotRequested | Thumb::Pending => {
                                if matches!(self.thumbs[i], Thumb::NotRequested) {
                                    self.workers.request_thumb(i);
                                    self.thumbs[i] = Thumb::Pending;
                                }
                                ui.painter().rect_filled(
                                    thumb_rect.shrink(20.0),
                                    4.0,
                                    Color32::from_gray(36),
                                );
                            }
                            Thumb::Failed => {
                                ui.painter().text(
                                    thumb_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "⚠",
                                    FontId::proportional(32.0),
                                    Color32::from_rgb(200, 120, 60),
                                );
                            }
                        }

                        if self.pages[i].video_path().is_some() {
                            paint_play_badge(ui.painter(), thumb_rect);
                        }

                        let name = &self.pages[i].display_name;
                        let label_rect = Rect::from_min_size(
                            pos2(rect.left() + 6.0, thumb_rect.bottom() + 2.0),
                            vec2(width - 12.0, LABEL_HEIGHT),
                        );
                        let galley = truncated_galley(ui, name, label_rect.width());
                        let pos = pos2(
                            label_rect.center().x - galley.size().x / 2.0,
                            label_rect.center().y - galley.size().y / 2.0,
                        );
                        ui.painter().galley(pos, galley, Color32::from_gray(220));

                        if resp.clicked() {
                            clicked = Some(i);
                        }
                        resp.on_hover_text(name);
                    }
                });
                let offset = out.state.offset.y.max(0.0);
                let top = ((offset / ROW_HEIGHT) as usize).min(rows.len().saturating_sub(1));
                self.sidebar_anchor = rows
                    .get(top)
                    .map(|&page| (page, offset - top as f32 * ROW_HEIGHT));
            });
        if let Some(i) = clicked {
            self.go_to(ctx, i);
            // The clicked thumbnail is already visible: don't jump the list around.
            self.scroll_to_current = false;
        }
    }

    /// The strip above the thumbnails while only animated pages are listed.
    fn filter_header(&self, ui: &mut egui::Ui, empty: bool, checking: bool) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, Color32::from_rgb(30, 50, 80));
        let text = if checking { "Animated only · checking…" } else { "Animated only (A)" };
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::proportional(13.0),
            Color32::from_gray(230),
        );
        if empty && !checking {
            let below = Rect::from_min_size(rect.left_bottom(), vec2(rect.width(), 80.0));
            painter.text(
                below.center(),
                Align2::CENTER_CENTER,
                "No animated items.\nPress A to show all.",
                FontId::proportional(14.0),
                Color32::from_gray(160),
            );
        }
    }

    fn viewer(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let area = ui.max_rect();
                let resp = ui.allocate_rect(area, Sense::click());
                let painter = ui.painter_at(area);

                // egui closes this menu by itself on Esc or a click elsewhere.
                resp.context_menu(|ui| {
                    if let Some(player) = self.player_mut() {
                        let label = if player.is_paused() { "Play" } else { "Pause" };
                        if ui.button(label).clicked() {
                            player.toggle_pause();
                            ui.close_menu();
                        }
                        let has_audio = player.has_audio();
                        if has_audio {
                            let label = if self.muted { "Unmute" } else { "Mute" };
                            if ui.add(egui::Button::new(label).shortcut_text("M")).clicked() {
                                self.toggle_mute();
                                ui.close_menu();
                            }
                        }
                        ui.separator();
                    }
                    if ui
                        .add(egui::Button::new("Load Folder…").shortcut_text("L"))
                        .clicked()
                    {
                        self.pick_folder_requested = true;
                        ui.close_menu();
                    }
                    if ui
                        .add(
                            egui::Button::new("Animated Only")
                                .selected(self.animated_only)
                                .shortcut_text("A"),
                        )
                        .clicked()
                    {
                        self.toggle_animated_only();
                        ui.close_menu();
                    }
                });
                self.menu_open = resp.context_menu_opened();

                if self.pages.is_empty() {
                    painter.text(
                        area.center(),
                        Align2::CENTER_CENTER,
                        format!(
                            "No viewable images found in\n{}\n\nPress L to load another folder, Esc to quit.",
                            self.folder.as_deref().unwrap_or(std::path::Path::new("")).display()
                        ),
                        FontId::proportional(20.0),
                        Color32::from_gray(180),
                    );
                    return;
                }

                // Z mode applies to images (not videos) taller than they are wide.
                let index = self.current;
                let tall = if self.fit_width && self.pages[index].video_path().is_none() {
                    let size = match (self.cache.get(&index), &self.thumbs[index]) {
                        (Some(Slot::Loaded(l)), _) => Some(l.frames[0].0.size_vec2()),
                        (None, Thumb::Ready(tex, _)) => Some(tex.size_vec2()),
                        _ => None,
                    };
                    size.filter(|s| s.y > s.x)
                } else {
                    None
                };
                // Where the image goes: scrolled at full width, or fitted to the screen.
                let mut scroll_bar = None;
                let tall_rect = tall.map(|size| {
                    let content_h = area.width() * size.y / size.x;
                    let max_scroll = (content_h - area.height()).max(0.0);
                    let (wheel, up, down, dt) = ctx.input(|i| {
                        (
                            if resp.hovered() { i.smooth_scroll_delta.y } else { 0.0 },
                            i.key_down(Key::ArrowUp),
                            i.key_down(Key::ArrowDown),
                            i.stable_dt.min(0.1),
                        )
                    });
                    let speed = area.height() * 1.5; // points per second while a key is held
                    self.scroll_y -= wheel * 2.0;
                    if up {
                        self.scroll_y -= speed * dt;
                    }
                    if down {
                        self.scroll_y += speed * dt;
                    }
                    if up || down {
                        ctx.request_repaint();
                    }
                    self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
                    if max_scroll > 0.0 {
                        scroll_bar = Some((self.scroll_y / content_h, area.height() / content_h));
                    }
                    let top = if max_scroll > 0.0 {
                        area.top() - self.scroll_y
                    } else {
                        area.center().y - content_h / 2.0
                    };
                    Rect::from_min_size(pos2(area.left(), top), vec2(area.width(), content_h))
                });
                let place = |size: egui::Vec2| tall_rect.unwrap_or_else(|| fit_rect(size, area, true));

                // Mouse wheel over the image flips pages (it scrolls instead in Z mode).
                if resp.hovered() && tall_rect.is_none() {
                    let dy = ctx.input(|i| i.raw_scroll_delta.y);
                    if dy != 0.0 && self.last_wheel_nav.elapsed() > Duration::from_millis(120) {
                        self.last_wheel_nav = Instant::now();
                        if let Some(t) = self.step(if dy < 0.0 { 1 } else { -1 }) {
                            self.go_to(ctx, t);
                        }
                    }
                }

                let mut info = format!(
                    "{} / {}   {}",
                    index + 1,
                    self.pages.len(),
                    self.pages[index].display_name
                );
                let mut bottom_inset = 0.0;
                if let Some(path) = self.pages[index].video_path() {
                    if self.video.as_ref().is_none_or(|(i, _)| *i != index) {
                        let mut player = Player::open(path);
                        if let Ok(p) = &mut player {
                            p.set_muted(self.muted);
                        }
                        self.video = Some((index, player));
                    }
                    let placeholder = match &self.thumbs[index] {
                        Thumb::Ready(tex, _) => Some(tex.clone()),
                        _ => None,
                    };
                    let Some((_, slot)) = &mut self.video else { unreachable!() };
                    match slot {
                        Ok(player) => {
                            bottom_inset = video_view(ctx, ui, &painter, area, &resp, player, placeholder);
                        }
                        Err(e) => {
                            painter.text(
                                area.center(),
                                Align2::CENTER_CENTER,
                                format!("Could not play {}\n{e}", self.pages[index].display_name),
                                FontId::proportional(18.0),
                                Color32::from_rgb(230, 140, 90),
                            );
                        }
                    }
                } else {
                match self.cache.get(&index) {
                    Some(Slot::Loaded(loaded)) => {
                        if self.anim.index != index || self.anim.frame >= loaded.frames.len() {
                            self.anim = Animation { index, frame: 0, frame_started: Instant::now() };
                        }
                        let frame_count = loaded.frames.len();
                        if frame_count > 1 {
                            let delay = loaded.frames[self.anim.frame].1;
                            let elapsed = self.anim.frame_started.elapsed();
                            if elapsed >= delay {
                                self.anim.frame = (self.anim.frame + 1) % frame_count;
                                // Keep cadence steady without spiralling after a stall.
                                self.anim.frame_started = if elapsed < delay * 2 {
                                    self.anim.frame_started + delay
                                } else {
                                    Instant::now()
                                };
                            }
                            let next_delay = loaded.frames[self.anim.frame].1;
                            let remaining =
                                next_delay.saturating_sub(self.anim.frame_started.elapsed());
                            ctx.request_repaint_after(remaining);
                        }
                        let tex = &loaded.frames[self.anim.frame].0;
                        let r = place(tex.size_vec2());
                        painter.image(tex.id(), r, unit_uv(), Color32::WHITE);
                        let [w, h] = loaded.original_size;
                        info.push_str(&format!("   {w}×{h}"));
                        if frame_count > 1 {
                            info.push_str(&format!("   frame {}/{}", self.anim.frame + 1, frame_count));
                        }
                    }
                    Some(Slot::Failed(err)) => {
                        painter.text(
                            area.center(),
                            Align2::CENTER_CENTER,
                            format!("Could not open {}\n{err}", self.pages[index].display_name),
                            FontId::proportional(18.0),
                            Color32::from_rgb(230, 140, 90),
                        );
                    }
                    None => {
                        // Show the thumbnail as a placeholder while the full image decodes.
                        if let Thumb::Ready(tex, _) = &self.thumbs[index] {
                            let r = place(tex.size_vec2());
                            painter.image(tex.id(), r, unit_uv(), Color32::from_gray(160));
                        }
                        painter.text(
                            area.center(),
                            Align2::CENTER_CENTER,
                            "Loading…",
                            FontId::proportional(18.0),
                            Color32::from_gray(200),
                        );
                    }
                }

                }

                // Slim scroll indicator on the right in Z mode.
                if let Some((start, len)) = scroll_bar {
                    let track = Rect::from_min_max(
                        pos2(area.right() - 7.0, area.top() + 4.0),
                        pos2(area.right() - 3.0, area.bottom() - 4.0),
                    );
                    let thumb = Rect::from_min_size(
                        pos2(track.left(), track.top() + track.height() * start),
                        vec2(track.width(), (track.height() * len).max(16.0)),
                    );
                    painter.rect_filled(thumb, 2.0, Color32::from_white_alpha(110));
                }
                if self.fit_width {
                    info.push_str("   fit width (Z)");
                }

                // Page indicator, bottom-right (above the video controls when shown).
                let galley = painter.layout_no_wrap(
                    info,
                    FontId::proportional(13.0),
                    Color32::from_gray(210),
                );
                let size = galley.size() + vec2(16.0, 8.0);
                let bg = Rect::from_min_size(
                    area.right_bottom() - size - vec2(8.0, 8.0 + bottom_inset),
                    size,
                );
                painter.rect_filled(bg, 4.0, Color32::from_black_alpha(160));
                painter.galley(bg.min + vec2(8.0, 4.0), galley, Color32::from_gray(210));

                // Brief notice (e.g. "Muted") at the top, fading out.
                if let Some((text, shown)) = self.notice {
                    let age = shown.elapsed().as_secs_f32();
                    if age < NOTICE_TIME {
                        let alpha = (NOTICE_TIME - age).min(0.4) / 0.4;
                        let galley = painter.layout_no_wrap(
                            text.to_owned(),
                            FontId::proportional(20.0),
                            Color32::WHITE,
                        );
                        let size = galley.size() + vec2(28.0, 14.0);
                        let bg = Rect::from_center_size(
                            pos2(area.center().x, area.top() + 24.0 + size.y / 2.0),
                            size,
                        );
                        painter.rect_filled(bg, 6.0, Color32::from_black_alpha((180.0 * alpha) as u8));
                        painter.galley(
                            bg.min + vec2(14.0, 7.0),
                            galley,
                            Color32::from_white_alpha((255.0 * alpha) as u8),
                        );
                        ctx.request_repaint();
                    } else {
                        self.notice = None;
                    }
                }
            });
    }
}

impl LiteView {
    /// The small window shown at launch: a single Load Folder button.
    fn start_screen(&mut self, ctx: &egui::Context) {
        let (open, quit) = ctx.input(|i| {
            (
                i.key_pressed(Key::L) || i.key_pressed(Key::O),
                i.key_pressed(Key::Escape),
            )
        });
        if quit {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if open {
            self.pick_folder_requested = true;
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let content_h = 120.0;
            ui.add_space(((ui.available_height() - content_h) / 2.0).max(8.0));
            ui.vertical_centered(|ui| {
                ui.heading("LiteView");
                ui.add_space(4.0);
                ui.label("Images, comics and videos");
                ui.add_space(18.0);
                let button = egui::Button::new(egui::RichText::new("Load Folder…").size(18.0))
                    .min_size(vec2(180.0, 42.0));
                if ui.add(button).clicked() {
                    self.pick_folder_requested = true;
                }
            });
        });
    }
}

impl eframe::App for LiteView {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.folder.is_none() {
            self.start_screen(ctx);
            if std::mem::take(&mut self.pick_folder_requested) {
                self.pick_folder(ctx);
            }
            return;
        }
        self.receive_results(ctx);
        self.handle_keys(ctx);
        if self.show_sidebar {
            self.sidebar(ctx);
        }
        self.viewer(ctx);

        if std::mem::take(&mut self.pick_folder_requested) {
            self.pick_folder(ctx);
        }
    }
}

fn unit_uv() -> Rect {
    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))
}

/// Largest rect with the image's aspect ratio that fits inside `bounds`, centred.
fn fit_rect(image: egui::Vec2, bounds: Rect, allow_upscale: bool) -> Rect {
    if image.x <= 0.0 || image.y <= 0.0 {
        return bounds;
    }
    let mut scale = (bounds.width() / image.x).min(bounds.height() / image.y);
    if !allow_upscale {
        scale = scale.min(1.0);
    }
    let size = image * scale;
    // Snap to whole pixels to avoid shimmering.
    let min = (bounds.center() - size / 2.0).round();
    Rect::from_min_size(min, size.round())
}

fn truncated_galley(ui: &egui::Ui, text: &str, width: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(FontId::proportional(12.0), Color32::from_gray(220)),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: width,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.fonts(|f| f.layout_job(job))
}

/// Small "play" badge drawn on video thumbnails.
fn paint_play_badge(painter: &egui::Painter, thumb: Rect) {
    let c = thumb.left_bottom() + vec2(18.0, -18.0);
    painter.circle_filled(c, 13.0, Color32::from_black_alpha(190));
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + vec2(-4.0, -7.0),
            c + vec2(7.0, 0.0),
            c + vec2(-4.0, 7.0),
        ],
        Color32::WHITE,
        egui::Stroke::NONE,
    ));
}

/// "A" badge drawn on thumbnails of animated GIF/PNG/WebP images (same spot as the video badge).
fn paint_animated_badge(painter: &egui::Painter, thumb: Rect) {
    let c = thumb.left_bottom() + vec2(18.0, -18.0);
    painter.circle_filled(c, 13.0, Color32::from_black_alpha(190));
    painter.text(
        c + vec2(0.0, 1.0),
        Align2::CENTER_CENTER,
        "A",
        FontId::proportional(16.0),
        Color32::WHITE,
    );
}

/// Draw a texture fitted into `bounds`, rotated clockwise by `quarter_turns` × 90°.
fn paint_rotated(
    painter: &egui::Painter,
    tex: &TextureHandle,
    bounds: Rect,
    quarter_turns: u8,
    tint: Color32,
) {
    let mut size = tex.size_vec2();
    if quarter_turns % 2 == 1 {
        size = vec2(size.y, size.x);
    }
    let r = fit_rect(size, bounds, true);
    let corners = [
        r.left_top(),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
    ];
    let uvs = [
        pos2(0.0, 0.0),
        pos2(1.0, 0.0),
        pos2(1.0, 1.0),
        pos2(0.0, 1.0),
    ];
    let mut mesh = egui::Mesh::with_texture(tex.id());
    for (j, corner) in corners.into_iter().enumerate() {
        let uv = uvs[(j + 4 - quarter_turns as usize % 4) % 4];
        mesh.vertices.push(egui::epaint::Vertex {
            pos: corner,
            uv,
            color: tint,
        });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

fn format_time(t: f64) -> String {
    let t = t.max(0.0) as u64;
    let (h, m, s) = (t / 3600, (t / 60) % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Plays the current video: shows the due frame and the auto-hiding controls bar.
/// Returns the height the controls cover at the bottom (0 when hidden).
fn video_view(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    area: Rect,
    resp: &egui::Response,
    player: &mut Player,
    placeholder: Option<TextureHandle>,
) -> f32 {
    let next = player.update(ctx);
    ctx.request_repaint_after(next);

    match player.texture() {
        Some(tex) => paint_rotated(painter, tex, area, player.rotation(), Color32::WHITE),
        None => {
            if let Some(err) = player.error() {
                painter.text(
                    area.center(),
                    Align2::CENTER_CENTER,
                    format!("Could not play this video\n{err}"),
                    FontId::proportional(18.0),
                    Color32::from_rgb(230, 140, 90),
                );
                return 0.0;
            }
            if let Some(tex) = placeholder {
                // The thumbnail is already rotated.
                paint_rotated(painter, &tex, area, 0, Color32::from_gray(160));
            }
        }
    }

    if resp.clicked() {
        player.toggle_pause();
    }

    let pointer_still = ctx.input(|i| i.pointer.time_since_last_movement()) > CONTROLS_TIMEOUT;
    let show = player.is_paused() || !pointer_still;
    if !show {
        if resp.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        // Wake up again when the pointer moves (egui repaints on input anyway).
        return 0.0;
    }
    ctx.request_repaint_after(Duration::from_secs_f32(CONTROLS_TIMEOUT));

    let bar = Rect::from_min_max(
        pos2(area.left(), area.bottom() - CONTROLS_HEIGHT),
        area.right_bottom(),
    );
    painter.rect_filled(bar, 0.0, Color32::from_black_alpha(170));
    // Clicks on the bar's background shouldn't fall through and pause the video.
    let _ = ui.interact(bar, ui.id().with("video-bar"), Sense::click());

    // Play / pause button.
    let button = Rect::from_center_size(pos2(bar.left() + 30.0, bar.center().y), vec2(36.0, 36.0));
    let b = ui.interact(button, ui.id().with("video-play"), Sense::click());
    let fg = if b.hovered() {
        Color32::WHITE
    } else {
        Color32::from_gray(220)
    };
    let c = button.center();
    if player.is_paused() {
        painter.add(egui::Shape::convex_polygon(
            vec![
                c + vec2(-7.0, -10.0),
                c + vec2(11.0, 0.0),
                c + vec2(-7.0, 10.0),
            ],
            fg,
            egui::Stroke::NONE,
        ));
    } else {
        for dx in [-5.0, 5.0] {
            painter.rect_filled(
                Rect::from_center_size(c + vec2(dx, 0.0), vec2(5.0, 20.0)),
                1.0,
                fg,
            );
        }
    }
    if b.clicked() {
        player.toggle_pause();
    }

    // Time and mute status.
    let duration = player.duration();
    let mut label = if duration > 0.0 {
        format!(
            "{} / {}",
            format_time(player.position()),
            format_time(duration)
        )
    } else {
        format_time(player.position())
    };
    if player.is_muted() {
        label.push_str("   muted");
    } else if !player.has_audio() {
        label.push_str("   no sound");
    }
    let text = painter.layout_no_wrap(label, FontId::proportional(14.0), Color32::from_gray(220));
    let text_w = text.size().x;
    painter.galley(
        pos2(button.right() + 10.0, bar.center().y - text.size().y / 2.0),
        text,
        Color32::WHITE,
    );

    // Seek bar.
    if duration > 0.0 {
        let left = button.right() + 24.0 + text_w;
        let right = bar.right() - 20.0;
        if right - left > 40.0 {
            let hit = Rect::from_min_max(pos2(left, bar.top()), pos2(right, bar.bottom()));
            let r = ui.interact(hit, ui.id().with("video-seek"), Sense::click_and_drag());
            let track_h = if r.hovered() || r.dragged() { 8.0 } else { 5.0 };
            let track = Rect::from_center_size(
                pos2((left + right) / 2.0, bar.center().y),
                vec2(right - left, track_h),
            );
            let mut frac = (player.position() / duration).clamp(0.0, 1.0) as f32;
            if let Some(p) = r.interact_pointer_pos() {
                if r.clicked() || r.dragged() || r.drag_stopped() {
                    let f = ((p.x - left) / (right - left)).clamp(0.0, 1.0);
                    let target = f as f64 * duration;
                    if (target - player.position()).abs() > duration * 0.002 {
                        player.seek(target);
                    }
                    frac = f;
                }
            }
            painter.rect_filled(track, track_h / 2.0, Color32::from_white_alpha(60));
            let done = Rect::from_min_max(
                track.min,
                pos2(track.left() + track.width() * frac, track.max.y),
            );
            painter.rect_filled(done, track_h / 2.0, Color32::from_rgb(70, 140, 230));
            painter.circle_filled(
                pos2(done.right(), track.center().y),
                track_h,
                Color32::WHITE,
            );
        }
    }

    CONTROLS_HEIGHT
}
