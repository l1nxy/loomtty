pub(crate) mod action;
pub(crate) mod background_image;
pub(crate) mod clipboard_image;
pub(crate) mod context_menu;
pub(crate) mod debug_metrics;
pub(crate) mod event;
pub(crate) mod ime;
pub(crate) mod key_encode;
pub(crate) mod keyboard;
pub(crate) mod loom_ui_adapter;
pub(crate) mod modal_state;
pub(crate) mod mouse;
pub(crate) mod notification;
pub(crate) mod open;
pub(crate) mod overview;
pub(crate) mod palette;
pub(crate) mod paste_dialog;
pub(crate) mod paste_guard;
pub(crate) mod render;
pub(crate) mod resize;
pub(crate) mod status_bar;
pub(crate) mod sync;
pub(crate) mod top_bar;
pub(crate) mod ui;

use crossbeam_channel::{Receiver, Sender};
use loom_anim::manager::{AnimConfig, AnimationManager};
use loom_config::config::{LoomConfig, StatusBarPosition};
use loom_gpu::{GlyphAtlasGpu, Renderer};
use loom_layout::geometry::ViewSize;
use loom_layout::workspace_set::WorkspaceSet;
use loom_protocol::message::*;
use loom_render::glyph_cache::{GlyphCache, GlyphEntry, GlyphInstance, PaneGlyphRange};
use loom_render::rect::{PaneRectRange, Rect};
use loom_render::shaper::TextShaper;
use loom_render::terminal::{ColorTable, TerminalView};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::event_loop::EventLoopProxy;
use winit::keyboard::ModifiersState;
use winit::window::Window;

// Re-export core types so existing `use super::*` in submodules still works.
pub(crate) use loom_app::app::{
    AppModel, ClientImagePlacement, ConnectionKind, ConnectionSlot, ContextMenu, ContextMenuAction,
    ContextMenuItem, GestureState, HoveredLink, ModalKind, PaletteEntryKind, PasteButton,
    PendingPaste, PendingPasteTarget, ReconnectPlan, RemoteConnectionConfig, ResizeDragState,
    ScrollbarDragInfo, SearchMatch, Selection, ServerEvent, TopBarHoverRegion,
};
use loom_layout::geometry::Rect as GeoRect;

#[derive(Clone, Copy)]
pub(crate) struct CommandPaletteLayout {
    pub panel_x: f32,
    pub panel_y: f32,
    pub panel_w: f32,
    pub panel_h: f32,
    pub row_h: f32,
    pub visible_rows: usize,
    pub text_x: f32,
    pub text_y: f32,
    pub sep_y: f32,
}

/// Reusable render buffers (cleared each frame).
pub(crate) struct RenderBuffers {
    pub bg_rects: Vec<Rect>,
    pub bg_rect_ranges: Vec<PaneRectRange>,
    pub glyphs: Vec<GlyphInstance>,
    pub color_glyphs: Vec<GlyphInstance>,
    pub dirty_bg_ranges: Vec<(usize, usize)>,
    pub dirty_glyph_ranges: Vec<(usize, usize)>,
    pub dirty_color_ranges: Vec<(usize, usize)>,
    pub glyph_batches: Vec<PaneGlyphRange>,
    pub color_glyph_batches: Vec<PaneGlyphRange>,
    pub active_glyph_batches: Vec<PaneGlyphRange>,
    pub active_color_glyph_batches: Vec<PaneGlyphRange>,
    /// Reused per-frame storage for the assembled SDF rect stream
    /// (pane focus rings + cached chrome + transient overlays).
    /// Without this, `assemble_scene` allocated a fresh `Vec` every
    /// frame while every other buffer cycled via `mem::take` — a
    /// small but consistent ~96 KB / frame heap churn at the 1024-rect
    /// cap.
    pub ui_sdf_rects: Vec<loom_render::sdf_rect::SdfRect>,
}

#[derive(Default)]
pub(crate) struct CachedUiScene {
    pub key: Option<u64>,
    pub glyphs: Vec<GlyphInstance>,
    pub color_glyphs: Vec<GlyphInstance>,
    /// SDF-shader chrome rects emitted by loom-ui-painted widgets
    /// (rounded / bordered / shadowed).
    pub sdf_rects: Vec<loom_render::sdf_rect::SdfRect>,
    /// Index into `glyphs` where the Overlay layer begins. Anything
    /// before it is `ChromeLayer::Base`. Set by `frame.paint` after
    /// the base pass completes; Overlay primitives append onto the same
    /// Vec, so `[..base_glyph_end]` is base, `[base_glyph_end..]` is
    /// overlay. The renderer issues two GPU passes against these
    /// ranges so overlay rects cover base glyphs.
    pub base_glyph_end: usize,
    pub base_color_glyph_end: usize,
    pub base_sdf_end: usize,
    /// Index into `glyphs` where the Top layer begins (and the Overlay
    /// layer ends). Set after the overlay pass. The Top layer holds
    /// always-on-top popups (context menus, debug panel) that must
    /// occlude even Overlay-layer modals — e.g. the settings panel's
    /// enum-picker dropdown, which has to cover the panel's own row
    /// labels. Without a third tier, those labels (Overlay glyphs) would
    /// paint over the dropdown's background (an Overlay rect), since the
    /// GPU draws all of a layer's rects before any of its glyphs.
    pub overlay_glyph_end: usize,
    pub overlay_color_glyph_end: usize,
    pub overlay_sdf_end: usize,
}

impl CachedUiScene {
    pub fn clear(&mut self) {
        self.key = None;
        self.glyphs.clear();
        self.color_glyphs.clear();
        self.sdf_rects.clear();
        self.base_glyph_end = 0;
        self.base_color_glyph_end = 0;
        self.base_sdf_end = 0;
        self.overlay_glyph_end = 0;
        self.overlay_color_glyph_end = 0;
        self.overlay_sdf_end = 0;
    }
}

impl RenderBuffers {
    pub fn clear_scene_buffers(&mut self) {
        self.bg_rects.clear();
        self.bg_rect_ranges.clear();
        self.glyphs.clear();
        self.color_glyphs.clear();
        self.dirty_bg_ranges.clear();
        self.dirty_glyph_ranges.clear();
        self.dirty_color_ranges.clear();
        self.glyph_batches.clear();
        self.color_glyph_batches.clear();
        self.active_glyph_batches.clear();
        self.active_color_glyph_batches.clear();
    }
}

/// Resolved UI-font inputs shared by `FontInitParams` (atlas) and the
/// `UiTextShaper`. Produced by [`App::resolve_ui_font_init`].
pub(crate) struct UiFontInit {
    pub path: Option<(String, u32)>,
    pub id: Option<loom_render::fontdb::ID>,
    pub pixel_size: Option<f32>,
}

pub(crate) struct App {
    /// Core logic state — platform-agnostic.
    pub core: AppModel,
    pending_local_attach: Option<Receiver<String>>,
    ime_target: Option<ime::Target>,
    ime_generation: u64,

    // --- Shell-only fields (GPU / windowing / platform) ---
    pub window: Option<Arc<Window>>,
    /// AppKit owns tabs; GPU chrome keeps only the terminal hints/status row.
    pub native_window_chrome: bool,
    #[cfg(target_os = "macos")]
    pub native_quick_terminal: bool,
    #[cfg(target_os = "macos")]
    pub native_initially_hidden: bool,
    pub renderer: Option<Renderer>,
    pub glyph_cache: Option<GlyphCache>,
    pub glyph_atlas_gpu: Option<GlyphAtlasGpu>,
    pub text_shaper: Option<TextShaper>,
    /// Shaper for UI chrome text (palette, tab bar, status bar, …). Separate
    /// from `text_shaper` so UI can use a proportional font while the
    /// terminal grid stays monospaced. Stored in a `RefCell` so paint paths
    /// that borrow `UiContext` immutably can still drive the LRU cache.
    pub ui_shaper: Option<std::cell::RefCell<loom_render::ui_shaper::UiTextShaper>>,
    pub dpi_scale: f64,
    pub modifiers: ModifiersState,
    pub cached_views: HashMap<u64, TerminalView>,
    pub last_mouse_pos: Option<(f32, f32)>,
    pub render_bufs: RenderBuffers,
    pub clipboard: Option<arboard::Clipboard>,
    pub mouse_left_held: bool,
    pub mouse_left_passthrough: bool,
    pub cached_color_table: ColorTable,
    /// Resolved theme tokens — pre-parsed once per config change so paint
    /// paths can read colors by token instead of hex-parsing every frame.
    pub cached_resolved_theme: loom_ui::ResolvedTheme,
    pub image_atlas_entries: HashMap<(u64, u64), GlyphEntry>,
    pub cached_ui_scene: CachedUiScene,
    /// Hash of the last successfully rendered visual state.
    pub last_render_snapshot: Option<u64>,
    /// Frame-pipeline debug metrics. Disabled by default; toggled by
    /// `Ctrl+Alt+P` (event.rs) or pre-enabled via `LOOM_DEBUG_PERF=1`.
    /// While enabled, forces continuous redraws so the panel's numbers
    /// stay live.
    pub debug_metrics: debug_metrics::DebugMetrics,
    /// Whether the window currently has input focus.
    pub window_focused: bool,
    pub config_watcher: Option<notify::RecommendedWatcher>,
    pub config_change_rx: Option<crossbeam_channel::Receiver<()>>,
    /// Deadline after a settings.toml self-write before which any
    /// `config_change_rx` tick is assumed to be that write's notify
    /// echo. Lets us skip a redundant reload without clobbering the
    /// in-memory live preview from a stepper / dropdown press. Used
    /// instead of a counter so a missed echo (notify backends may
    /// emit `Create`/`Remove`/`Rename` for an atomic temp-file
    /// rename, none of which match the watcher's `is_modify()`
    /// filter) can't permanently swallow a future external edit —
    /// the deadline expires and reload resumes.
    pub pending_self_config_write_deadline: Option<std::time::Instant>,
    /// Whether settings-panel mutations write back to `settings.toml`.
    /// `true` in production; tests flip it off so exercising the
    /// dispatcher doesn't touch the developer's real config file or
    /// race other tests on the user-wide temp-sibling path.
    pub persist_settings_to_disk: bool,
    /// In-flight background-image decode. The worker thread spawned by
    /// `reload_background_image` decodes a (possibly multi-MB) image
    /// off the main thread, then sends the result back here + wakes the
    /// event loop. `apply_pending_background_image` drains it next iteration
    /// and pushes the RGBA bytes to the renderer. Tagged with the path
    /// the decode was started for so a stale result (user changed the
    /// path mid-decode) gets discarded instead of overwriting a newer
    /// upload.
    pub pending_background_image_decode: Option<(
        String,
        crossbeam_channel::Receiver<
            anyhow::Result<Option<crate::app::background_image::DecodedImage>>,
        >,
    )>,
    /// Latest pending resize event and its timestamp.
    pub pending_resize: Option<(winit::dpi::PhysicalSize<u32>, Instant)>,
    /// Deferred DPI change — applied when resize settles to avoid atlas churn.
    pub pending_dpi: Option<f64>,
    /// Proxy to wake the event loop from background IO threads.
    pub event_loop_proxy: Option<EventLoopProxy<()>>,
    /// Coalesced redraw request latched until the event loop reaches AboutToWait.
    pub pending_redraw: bool,
    /// UI-only ephemeral hover state for overview tiles (workspace index +
    /// pane id under the cursor). Was on `AppModel.overview.hovered_pane`;
    /// moved here so the platform-agnostic core stays free of UI state.
    pub overview_hovered_pane: Option<(usize, u64)>,
    /// `hit_id` captured at the most recent mouse-down on chrome,
    /// retained until mouse-up. Threaded through `UiContext` →
    /// `PaintCtx::active_hit_id` so `.active(|s| ...)` refinements
    /// fire while a button is held on a hit-id'd chrome element.
    /// `None` outside of a press. Sticky on drag — moving the cursor
    /// off the press target keeps the value set; only mouse-up clears
    /// it.
    pub active_hit_id: Option<u64>,
    /// Active pane-resize / column-resize / scrollbar-drag state. UI
    /// input bookkeeping with no model meaning — only mouse handlers in
    /// this crate read or mutate it. Was on `AppModel`; moved out to
    /// keep the platform-agnostic core free of UI input state.
    pub drag: loom_app::app::ResizeDragState,
    /// Touchpad gesture tracking (per-row swipe + scroll accumulator).
    /// Pure UI input state — only mouse-wheel / pan handlers in this
    /// crate touch it. Was on `AppModel`.
    pub gestures: loom_app::app::GestureState,
    /// Whether the terminal cursor is currently in its visible blink
    /// half. Pure UI animation state — toggled by the event loop tick
    /// (`event.rs`) and reset on key input (`keyboard.rs`); read by
    /// the renderer to gate the cursor primitive. Was on `AppModel`.
    pub cursor_blink_visible: bool,
    /// Timestamp of the last cursor-blink toggle. Pairs with
    /// `cursor_blink_visible` to drive the blink interval. UI-only.
    pub cursor_blink_timer: Instant,
    /// Most recent focus-follows-mouse trigger: `(pane_id,
    /// timestamp_of_switch)`. The mouse handler reads this to debounce
    /// repeated switches inside the configured cooldown window. Pure
    /// input gesture state, no model meaning. Was on `AppModel`.
    pub last_focus_follows_mouse: Option<(u64, Instant)>,
    /// Timestamp of the previous frame, used to compute `dt` for the
    /// animation tick at the top of `render()`. Pure render-loop
    /// bookkeeping with no model meaning. Was on `AppModel`.
    pub last_frame: Instant,
    /// Horizontal scroll offset (px) for the inline pane-tab strip in
    /// the top bar. Pure UI ephemera — readers/writers all live in this
    /// crate: mouse wheel handler (mouse.rs), top-bar visibility helper
    /// (top_bar.rs::ensure_active_pane_tab_visible — re-clamps to the
    /// current workspace's max each paint), top-bar paint
    /// (ui/top_bar/mod.rs), and the chrome cache hash (render.rs).
    ///
    /// Note: workspace switches don't explicitly reset this — same
    /// behaviour as when the field lived on `AppModel`. The next paint
    /// re-clamps to the new workspace's max scroll, which is enough to
    /// keep the strip visually correct, though scroll position can
    /// "carry over" between workspaces with similar tab counts.
    pub pane_tab_scroll: f32,
    /// Notify handle shared with the active connection's IO thread so the UI
    /// can trigger `Cancelled` mid-connect. Exists only while the active slot
    /// is still in a transient `!connected` state — slot switches drop it.
    pub connection_cancel: Option<Arc<tokio::sync::Notify>>,
    /// `loomtty remote --transport`: overrides the configured transport for
    /// every remote connection this process opens.
    pub transport_override: Option<loom_config::schema::RemoteTransport>,

    /// Redraw-gating ticker for the new `loom-ui` animation layer.
    ///
    /// `loom-motion::AnimProp` instances call `wake()` / `sleep()` on
    /// this shared counter as they transition, so `advance_animations`
    /// can OR `motion_ticker.is_animating()` with `AnimationManager`'s
    /// bool to decide whether to schedule another frame. Distinct from
    /// `core.anim_mgr` (which animates pane compositor state); the two
    /// tickers coexist while widgets migrate over one at a time.
    pub motion_ticker: Arc<loom_motion::Ticker>,

    /// Persistent Taffy layout tree shared by every `loom-ui` paint /
    /// hit-test call this frame. The tree is `clear()`ed and rebuilt
    /// each call but its SlotMap allocator is preserved, so layout
    /// nodes don't bounce through the system allocator on every chrome
    /// paint. See `loom_ui::paint_tree_into_with` for the mechanism.
    pub ui_taffy_tree: std::cell::RefCell<crate::app::ui::types::UiTaffyTree>,

    /// Bump arena for loom-ui Element trees. Cleared at the start of
    /// every chrome / transient paint pass so the per-frame element
    /// tree (every `Div`, `Text`, etc.) allocates by pointer-bump
    /// instead of `Box::new`. The bin crate publishes this arena via
    /// `ElementArenaScope` around each paint call so `AnyElement::new`
    /// inside `Div::child` lands here. See `loom_ui::arena`.
    pub ui_arena: std::cell::RefCell<loom_ui::Arena>,

    /// Cross-frame state for stateful UI elements (scroll offsets,
    /// virtual list anchors, hover timers). Keyed by
    /// `(ElementId, TypeId)` and queried via `cx.states.use_state(id)`
    /// inside `Element::paint`. Survives across frames as long as the
    /// element's id remains stable; entries can be flushed via
    /// `ElementStates::clear_id` when an element is permanently gone.
    pub ui_states: std::cell::RefCell<loom_ui::ElementStates>,

    /// Single-slot cache of the settings panel's hover hit_id at a
    /// given cursor position. The hover handler (`dispatch_ui_hover`)
    /// runs a full layout pass per mouse move to compute the hit_id;
    /// the render path's `current_settings_hover` would do the same
    /// layout again to feed the chrome cache hash. With this cache,
    /// `frame.hover`'s Settings branch writes the result here and the
    /// render path reads it for free as long as `(mouse_pos,
    /// category, visible, viewport)` matches. Cache key auto-
    /// invalidates on any of those changing — no explicit flush
    /// needed.
    pub cached_settings_hover: std::cell::Cell<Option<SettingsHoverCacheEntry>>,
}

/// Cache entry for [`App::cached_settings_hover`]. Matched by every
/// field; a single mismatch (cursor moved, category switched, panel
/// closed, viewport resized) treats it as a miss and recomputes.
#[derive(Clone, Copy, Debug)]
pub struct SettingsHoverCacheEntry {
    /// `(mx, my)` in `f32::to_bits()` so the entry can derive `Eq`
    /// without an `f32` epsilon dance — the cursor coords come
    /// straight from winit, so bit equality across frames is exact
    /// when the mouse hasn't moved.
    pub mouse_pos_bits: (u32, u32),
    pub category: loom_app::app::SettingsCategory,
    pub visible: bool,
    /// `(vw, vh)` in `f32::to_bits()` so a resize invalidates the
    /// cache (panel geometry is a function of viewport size).
    pub viewport_bits: (u32, u32),
    pub hit_id: Option<u64>,
}

impl App {
    const COMMAND_PALETTE_MIN_WIDTH: f32 = 300.0;
    const COMMAND_PALETTE_EDGE_MARGIN: f32 = 20.0;
    const COMMAND_PALETTE_MAX_HEIGHT_RATIO: f32 = 0.6;
    const COMMAND_PALETTE_INPUT_PAD_X: f32 = 8.0;
    const COMMAND_PALETTE_INPUT_PAD_Y: f32 = 4.0;
    const COMMAND_PALETTE_BOTTOM_PAD: f32 = 4.0;

    pub(crate) fn reset_cursor_blink(&mut self) {
        self.cursor_blink_visible = true;
        self.cursor_blink_timer = Instant::now();
    }

    fn transformed_tile_rect_for_zoom(
        tile_rect: GeoRect,
        zoom: f32,
        zoom_threshold: f32,
        vw: f32,
        vh: f32,
    ) -> GeoRect {
        if zoom < zoom_threshold {
            let cx = vw / 2.0;
            let cy = vh / 2.0;
            GeoRect::new(
                cx + (tile_rect.x - cx) * zoom,
                cy + (tile_rect.y - cy) * zoom,
                tile_rect.w * zoom,
                tile_rect.h * zoom,
            )
        } else {
            tile_rect
        }
    }

    fn transformed_tile_rect(&self, tile_rect: GeoRect, zoom: f32, vw: f32, vh: f32) -> GeoRect {
        Self::transformed_tile_rect_for_zoom(
            tile_rect,
            zoom,
            self.core.config.animation.zoom_threshold,
            vw,
            vh,
        )
    }

    fn overview_visible_tiles(
        &self,
        zoom: f32,
        view_offset_x: f32,
        view_offset_y: f32,
    ) -> Vec<(u64, GeoRect, bool)> {
        let tiles = self
            .core
            .workspaces
            .all_tiles_2d(view_offset_x, view_offset_y);
        let (vw, vh) = self.command_palette_viewport_size();
        let margin_x = (vw * 0.25).max(96.0);
        let margin_y = (vh * 0.25).max(96.0);
        let clip = GeoRect::new(
            -margin_x,
            -margin_y,
            vw + margin_x * 2.0,
            vh + margin_y * 2.0,
        );
        let zoom_threshold = self.core.config.animation.zoom_threshold;

        tiles
            .into_iter()
            .filter(|(_, rect, _)| {
                Self::transformed_tile_rect_for_zoom(*rect, zoom, zoom_threshold, vw, vh)
                    .intersection(&clip)
                    .is_some()
            })
            .collect()
    }

    /// Resolve the UI font path / id / pixel size from `config`.
    pub(crate) fn resolve_ui_font_init(config: &LoomConfig, dpi_scale: f64) -> UiFontInit {
        let ui_override = config.font.ui.as_ref();

        // Resolve the family name. When no `[font.ui]` is configured, use
        // the system default sans-serif (Segoe UI on Windows, system sans
        // on Linux, SF Pro on macOS) so UI chrome gets a proportional font.
        let family = ui_override.map(|u| u.family.as_str()).unwrap_or("");
        let size_pt = ui_override.map(|u| u.size).unwrap_or(config.font.size);

        let (path, id) = match loom_render::ui_shaper::resolve_ui_font(family) {
            Some((p, idx, fid)) => {
                log::info!(
                    "UI font resolved: '{}' → {}",
                    if family.is_empty() {
                        "(system sans-serif)"
                    } else {
                        family
                    },
                    p
                );
                (Some((p, idx)), Some(fid))
            }
            None => {
                if !family.is_empty() {
                    log::warn!(
                        "UI font '{}' not found, falling back to terminal font",
                        family
                    );
                }
                (None, None)
            }
        };
        // Round to integer ppem so DWrite's NATURAL_SYMMETRIC hinting
        // grid lands on whole pixels — fractional ppem (e.g. 10pt → 13.33px)
        // makes proportional UI glyphs render as if hinting were disabled,
        // softening edges of W/M and similar dense-stroke characters.
        let ui_px = loom_render::font_pixels(size_pt, dpi_scale).round();
        UiFontInit {
            path,
            id,
            pixel_size: Some(ui_px),
        }
    }

    /// Build a [`UiTextShaper`] from a resolved [`UiFontInit`]. When `init`
    /// has no path (no override or unknown family), the shaper falls back to
    /// the terminal font so UI text still shapes.
    ///
    /// CJK/emoji fallback fonts and the font resolver are always taken from
    /// the terminal shaper — they're the same system fonts regardless of
    /// whether the UI uses a proportional or the terminal's monospaced font.
    pub(crate) fn build_ui_shaper(
        init: &UiFontInit,
        terminal_shaper: &TextShaper,
        config_font_size_pt: f32,
        dpi_scale: f64,
        cell_width: f32,
        cell_height: f32,
    ) -> loom_render::ui_shaper::UiTextShaper {
        use loom_render::ui_shaper::UiFontData;

        let id = init.id.or_else(|| terminal_shaper.primary_font_id());

        // CoreText loads file URLs; rustybuzz can share the terminal shaper's
        // font bytes. Always keep a path fallback for fonts not held as bytes.
        let font_source = |id: Option<loom_render::fontdb::ID>, path: Option<(String, u32)>| {
            #[cfg(not(target_os = "macos"))]
            if let Some((data, index)) = id.and_then(|fid| terminal_shaper.font_data_arc(fid)) {
                return Some(UiFontData::Shared(data, index));
            }
            #[cfg(target_os = "macos")]
            let _ = id;
            path.map(|(p, i)| UiFontData::Path(p, i))
        };
        let primary = font_source(
            id,
            init.path
                .clone()
                .or_else(|| terminal_shaper.primary_font_path()),
        );
        let cjk = font_source(
            terminal_shaper.cjk_font_id(),
            terminal_shaper.cjk_font_path(),
        );
        let emoji = font_source(
            terminal_shaper.emoji_font_id(),
            terminal_shaper.emoji_font_path(),
        );

        let pixel_size = init
            .pixel_size
            .unwrap_or_else(|| loom_render::font_pixels(config_font_size_pt, dpi_scale));
        // Terminal primary font as last-resort fallback — covers Braille,
        // box drawing, Nerd Font icons that the proportional UI font lacks.
        let terminal_primary = font_source(
            terminal_shaper.primary_font_id(),
            terminal_shaper.primary_font_path(),
        );

        loom_render::ui_shaper::UiTextShaper::new(loom_render::ui_shaper::UiShaperParams {
            primary,
            primary_id: id,
            terminal_primary,
            terminal_primary_id: terminal_shaper.primary_font_id(),
            cjk,
            cjk_id: terminal_shaper.cjk_font_id(),
            emoji,
            emoji_id: terminal_shaper.emoji_font_id(),
            resolver: Some(terminal_shaper.font_resolver()),
            pixel_size,
            fallback_advance: cell_width,
            fallback_line_height: cell_height,
        })
    }

    pub fn new(config: LoomConfig, session_name: impl Into<String>) -> Self {
        #[cfg(target_os = "macos")]
        let config = {
            let mut config = config;
            if config.theme.follows_system() {
                config
                    .theme
                    .resolve_for_appearance(crate::macos::system_dark_appearance().unwrap_or(true));
            }
            config
        };
        let cached_color_table = ColorTable::new(&config);
        let cached_resolved_theme = loom_ui::ResolvedTheme::from_config(&config.theme);
        let core = AppModel::new(config, session_name);
        App {
            core,
            pending_local_attach: None,
            window: None,
            native_window_chrome: false,
            #[cfg(target_os = "macos")]
            native_quick_terminal: false,
            #[cfg(target_os = "macos")]
            native_initially_hidden: false,
            renderer: None,
            glyph_cache: None,
            glyph_atlas_gpu: None,
            text_shaper: None,
            ui_shaper: None,
            dpi_scale: 1.0,
            modifiers: ModifiersState::empty(),
            cached_views: HashMap::new(),
            last_mouse_pos: None,
            render_bufs: RenderBuffers {
                bg_rects: Vec::new(),
                bg_rect_ranges: Vec::new(),
                glyphs: Vec::new(),
                color_glyphs: Vec::new(),
                dirty_bg_ranges: Vec::new(),
                dirty_glyph_ranges: Vec::new(),
                dirty_color_ranges: Vec::new(),
                glyph_batches: Vec::new(),
                color_glyph_batches: Vec::new(),
                active_glyph_batches: Vec::new(),
                active_color_glyph_batches: Vec::new(),
                ui_sdf_rects: Vec::new(),
            },
            clipboard: arboard::Clipboard::new().ok(),
            mouse_left_held: false,
            mouse_left_passthrough: false,
            cached_color_table,
            cached_resolved_theme,
            image_atlas_entries: HashMap::new(),
            cached_ui_scene: CachedUiScene::default(),
            last_render_snapshot: None,
            debug_metrics: {
                let mut m = debug_metrics::DebugMetrics::new();
                if std::env::var("LOOM_DEBUG_PERF")
                    .ok()
                    .filter(|v| !v.is_empty() && v != "0")
                    .is_some()
                {
                    m.set_enabled(true);
                }
                m
            },
            window_focused: true,
            ime_target: None,
            ime_generation: 0,
            config_watcher: None,
            config_change_rx: None,
            pending_self_config_write_deadline: None,
            persist_settings_to_disk: true,
            pending_background_image_decode: None,
            pending_resize: None,
            pending_dpi: None,
            event_loop_proxy: None,
            pending_redraw: false,
            overview_hovered_pane: None,
            active_hit_id: None,
            pane_tab_scroll: 0.0,
            drag: ResizeDragState {
                col_dragging: None,
                col_right_idx: None,
                col_start_x: 0.0,
                col_start_width: 0.0,
                col_delta: 0.0,
                tile_dragging: None,
                tile_start_y: 0.0,
                scrollbar_dragging: None,
                context_menu_scrollbar_dragging: None,
            },
            gestures: loom_app::app::GestureState {
                scroll_accum: 0.0,
                scroll_lines_accum: 0.0,
                scroll_pixels_accum: 0.0,
                row_active: false,
                row_start: 0,
            },
            cursor_blink_visible: true,
            cursor_blink_timer: Instant::now(),
            last_focus_follows_mouse: None,
            last_frame: Instant::now(),
            connection_cancel: None,
            transport_override: None,
            motion_ticker: Arc::new(loom_motion::Ticker::new()),
            ui_taffy_tree: std::cell::RefCell::new(taffy::TaffyTree::new()),
            // 256 KB initial chunk — enough for a typical chrome paint
            // (~150 elements × ~100 bytes each fits in well under that),
            // grows automatically if a frame outsizes it.
            ui_arena: std::cell::RefCell::new(loom_ui::Arena::new(256 * 1024)),
            ui_states: std::cell::RefCell::new(loom_ui::ElementStates::new()),
            cached_settings_hover: std::cell::Cell::new(None),
        }
    }

    /// Connect to the server, either locally or via remote SSH tunnel.
    ///
    /// Returns the message/event channels and a `Notify` handle the caller
    /// should stash in `App::connection_cancel`. Signalling that handle tears
    /// the tunnel down and surfaces `DisconnectReason::Cancelled`.
    pub fn connect(
        &self,
        viewport: loom_protocol::codec::ClientHello,
    ) -> std::io::Result<(
        Sender<ClientMessage>,
        Receiver<ServerEvent>,
        Arc<tokio::sync::Notify>,
    )> {
        let proxy = self.event_loop_proxy.clone();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = if let Some(ref rc) = self.core.remote_config {
            let opts = crate::remote_kcp::options_for(
                &self.core.config.remote,
                self.transport_override,
                &rc.host,
                rc.port,
            );
            crate::connection::connect_remote(
                &rc.host,
                rc.port,
                rc.ssh_port,
                opts,
                viewport,
                proxy,
                cancel.clone(),
            )?
        } else {
            crate::connection::connect_or_spawn(
                &self.core.session_name,
                viewport,
                proxy,
                cancel.clone(),
            )?
        };
        Ok((tx, rx, cancel))
    }

    /// Save the current per-connection state into a ConnectionSlot and reset App fields.
    fn save_current_to_slot(&mut self) -> Option<ConnectionSlot> {
        let server_tx = self.core.server_tx.take()?;
        let server_rx = self.core.server_rx.take()?;
        // Cancel handle is tied to the active slot only — if the user
        // backgrounds a still-connecting slot, they can't Esc-cancel it from
        // the background. Dropping the handle is safe because the IO thread
        // keeps its own clone.
        self.connection_cancel = None;

        let kind = if let Some(ref rc) = self.core.remote_config {
            ConnectionKind::Remote {
                host: rc.host.clone(),
                port: rc.port,
                ssh_port: rc.ssh_port,
            }
        } else {
            ConnectionKind::Local
        };

        let initial_view = self.core.workspaces.view_size;
        let column_gap = self.core.config.appearance.column_gap;

        Some(ConnectionSlot {
            id: self.core.active_slot_id.clone(),
            kind,
            session_name: std::mem::take(&mut self.core.session_name),
            server_tx,
            server_rx,
            pane_grids: std::mem::take(&mut self.core.pane_grids),
            workspaces: std::mem::replace(
                &mut self.core.workspaces,
                WorkspaceSet::new_with_gaps(initial_view, column_gap, column_gap),
            ),
            expected_pane_ids: std::mem::take(&mut self.core.expected_pane_ids),
            connected: std::mem::replace(&mut self.core.connected, false),
            reconnect_state: self.core.reconnect_state.take(),
            pending_session_name: self.core.pending_session_name.take(),
            anim_mgr: std::mem::replace(&mut self.core.anim_mgr, AnimationManager::new()),
            workspace_last_pane_ids: std::mem::take(&mut self.core.workspace_last_pane_ids),
            selection: self.core.selection.take(),
            broadcast_mode: std::mem::replace(&mut self.core.broadcast_mode, false),
            image_placements: std::mem::take(&mut self.core.image_placements),
            pending_events: std::mem::take(&mut self.core.buffered_events),
        })
    }

    /// Restore per-connection state from a ConnectionSlot into App fields.
    fn restore_from_slot(&mut self, slot: ConnectionSlot) {
        self.core.active_slot_id = slot.id;
        self.core.session_name = slot.session_name;
        self.core.server_tx = Some(slot.server_tx);
        self.core.server_rx = Some(slot.server_rx);
        self.core.pane_grids = slot.pane_grids;
        self.core.workspaces = slot.workspaces;
        self.core.expected_pane_ids = slot.expected_pane_ids;
        self.core.connected = slot.connected;
        self.core.reconnect_state = slot.reconnect_state;
        self.core.pending_session_name = slot.pending_session_name;
        self.core.anim_mgr = slot.anim_mgr;
        // Same rationale as finalize_authoritative_session_switch: the
        // incoming anim_mgr's col_widths reflect the restored slot's own
        // layout, but switching slots is visually a full re-layout from
        // the user's perspective — trigger the same equalize animation.
        self.core.anim_mgr.col_widths_equalize_pending = true;
        self.core.workspace_last_pane_ids = slot.workspace_last_pane_ids;
        self.core.selection = slot.selection;
        self.core.broadcast_mode = slot.broadcast_mode;
        self.core.image_placements = slot.image_placements;

        // Replay any events that were consumed while the slot was backgrounded
        self.core.buffered_events.extend(slot.pending_events);

        // Set remote_config based on slot kind
        self.core.remote_config = match &slot.kind {
            ConnectionKind::Local => None,
            ConnectionKind::Remote {
                host,
                port,
                ssh_port,
            } => Some(RemoteConnectionConfig {
                host: host.clone(),
                port: *port,
                ssh_port: *ssh_port,
            }),
        };
    }

    /// A remote-only tab has no local channel. Resolve the session on a
    /// worker: the local control socket can take seconds to respond.
    fn request_local_session(&mut self) {
        if self.pending_local_attach.is_some() {
            return;
        }
        let preferred = self.core.local_session_hint.clone();
        let proxy = self.event_loop_proxy.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.pending_local_attach = Some(rx);
        std::thread::spawn(move || {
            let name = crate::choose_local_session(preferred.as_deref()).session_name;
            if tx.send(name).is_ok()
                && let Some(proxy) = proxy
            {
                let _ = proxy.send_event(());
            }
        });
    }

    fn attach_local_session(&mut self, session_name: String) {
        if self.core.remote_config.is_none() || self.core.background_slots.contains_key("local") {
            return;
        }
        // Do not move the live remote until the local I/O thread has started.
        let mut viewport = self.current_viewport();
        viewport.session_name = session_name.clone();
        let cancel = Arc::new(tokio::sync::Notify::new());
        match crate::connection::connect_or_spawn(
            &session_name,
            viewport,
            self.event_loop_proxy.clone(),
            cancel.clone(),
        ) {
            Ok((tx, rx)) => {
                self.activate_new_local(session_name, tx, rx);
                self.connection_cancel = Some(cancel);
            }
            Err(err) => {
                log::error!("could not attach to local session: {err}");
                self.send_desktop_notification("Local connection failed", &err.to_string());
            }
        }
    }

    fn activate_new_local(
        &mut self,
        session_name: String,
        tx: Sender<ClientMessage>,
        rx: Receiver<ServerEvent>,
    ) {
        self.background_current_slot();
        self.core.set_connection_target(None);
        self.core.local_session_hint = None;
        self.core.session_name = session_name;
        self.core.server_tx = Some(tx);
        self.core.server_rx = Some(rx);
        self.core.last_disconnect_reason = None;
        self.finish_slot_switch();
    }

    /// Switch to a background connection slot by ID.
    pub fn switch_to_slot(&mut self, target_id: &str) {
        let target = match self.core.background_slots.remove(target_id) {
            Some(slot) => slot,
            None => {
                log::warn!("no background slot with id: {target_id}");
                return;
            }
        };
        // Clean up cached session data for this slot
        self.core.cached_slot_sessions.remove(target_id);

        self.background_current_slot();
        self.restore_from_slot(target);
        self.finish_slot_switch();
    }

    fn background_current_slot(&mut self) {
        self.pending_local_attach = None;
        // Close transient UI state before saving — these are interactive
        // overlays that don't belong to a specific connection.
        if self.core.overview.active {
            self.core.exit_overview();
        }
        // First gate runs against the CURRENT slot's pane_grids,
        // before `save_current_to_slot` snapshots them. A live search
        // session must be torn down (scroll restored) here, while the
        // grid the snapshot belongs to is still the live one. Bare
        // `search_state = None` would freeze the saved slot's grid at
        // the last-match scroll position with no way to recover when
        // the slot is restored later. Paired with the post-restore
        // gate at line ~787 below — the two are not redundant; they
        // run against different pane_grids.
        self.enter_modal_close_peers(ModalKind::None);

        // Save current state to background
        if let Some(current) = self.save_current_to_slot() {
            self.core
                .background_slots
                .insert(current.id.clone(), current);
        }
    }

    fn finish_slot_switch(&mut self) {
        // Clear caches — they'll be rebuilt on next render
        self.clear_render_caches();

        // Update window title
        let suffix = match &self.core.remote_config {
            Some(rc) => format!(" (remote: {})", rc.host),
            None => String::new(),
        };
        if let Some(w) = &self.window {
            w.set_title(&format!(
                "{} [{}]{}",
                self.core.config.window.title, self.core.session_name, suffix
            ));
        }
        // Reset transient UI/interaction state that doesn't belong to the
        // restored slot — overview, drag, hover, gestures, etc.
        self.core.overview.active = false;
        self.overview_hovered_pane = None;
        self.core.overview.dragging = false;
        self.core.overview.drag_last_pos = None;
        self.core.anim_mgr.overview_zoom.jump_to(1.0);
        // If the restored slot had a live search session, restore its
        // pre-search scroll on the just-loaded pane grid before
        // clearing — `enter_modal_close_peers` does this through the
        // App-level `close_search_restore_scroll` path.
        self.enter_modal_close_peers(ModalKind::None);
        self.drag = ResizeDragState {
            col_dragging: None,
            col_right_idx: None,
            col_start_x: 0.0,
            col_start_width: 0.0,
            col_delta: 0.0,
            tile_dragging: None,
            tile_start_y: 0.0,
            scrollbar_dragging: None,
            context_menu_scrollbar_dragging: None,
        };
        self.gestures = GestureState {
            scroll_accum: 0.0,
            scroll_lines_accum: 0.0,
            scroll_pixels_accum: 0.0,
            row_active: false,
            row_start: 0,
        };
        self.pane_tab_scroll = 0.0;
        self.core.last_left_click = None;
        self.core.hovered_link = None;
        self.last_focus_follows_mouse = None;
        self.core.cached_local_sessions.clear();
        self.core.cached_remote_probes.clear();
        self.core.prediction.reset();

        // The window may have been resized while this slot was in the background.
        // Use apply_resize (not preview_resize) so we also send the Resize
        // message to the server — otherwise PTY dimensions stay at the slot's
        // save-time size and panels don't reflow.
        if let Some(renderer) = &self.renderer {
            let (w, h) = renderer.surface_size();
            self.apply_resize(winit::dpi::PhysicalSize::new(w, h));
        }

        // Sync window focus state — the server tracks this per-client for
        // DECSET 1004 PTY focus reporting, and it missed any focus changes
        // while this slot was in the background.
        self.core.send(ClientMessage::FocusChange {
            focused: self.window_focused,
        });

        // Pre-fetch session list for the new connection, and refresh all
        // other slot caches so cross-slot cycling has full visibility into
        // every slot's session list (otherwise we'd fall back to "last-active
        // session only" for the slots we're not currently on, and the cycle
        // would skip everything else).
        self.core.send(ClientMessage::ListSessions { all: false });
        self.core.refresh_all_slot_session_caches();

        // Process any events that accumulated while this slot was in the background
        self.process_server_events();
    }

    /// Create a new remote connection and switch to it.
    pub fn connect_remote_session(
        &mut self,
        host: String,
        port: u16,
        ssh_port: u16,
        session_name: String,
    ) {
        // Defence-in-depth: every upstream caller is supposed to have
        // validated already, but bypassing this gate would reach `ssh` with
        // untrusted bytes, so we re-check before spawning.
        if let Err(e) = crate::remote_validate::validate_fields(&host, port, ssh_port) {
            log::error!("refusing to connect to {host:?}: {e}");
            if let Some(palette) = &mut self.core.command_palette {
                palette.remote_error = Some(("Remote".to_string(), e.to_string()));
            }
            return;
        }

        let remote = RemoteConnectionConfig {
            host: host.clone(),
            port,
            ssh_port,
        };
        let slot_id = remote.slot_id();

        // Fresh attempt starts with no stale error hanging over the UI.
        self.core.last_disconnect_reason = None;

        // If a slot already exists for this remote, switch to it instead
        if self.core.background_slots.contains_key(&slot_id) {
            self.switch_to_slot(&slot_id);
            // Once connected, switch session within the remote server
            self.core
                .send(ClientMessage::SwitchSession { session_name });
            return;
        }

        self.background_current_slot();

        // Set up new remote connection
        self.core.set_connection_target(Some(remote));
        self.core.session_name = session_name;

        let viewport = self.current_viewport();
        match self.connect(viewport) {
            Ok((tx, rx, cancel)) => {
                self.core.server_tx = Some(tx);
                self.core.server_rx = Some(rx);
                self.connection_cancel = Some(cancel);
                // Record only after connection was successfully initiated.
                // session_name was moved into self.core above, so read it back.
                let attached = self.core.session_name.clone();
                self.core
                    .record_recent_host(&host, port, ssh_port, &attached);
                crate::recent_hosts::save(&self.core.recent_hosts);
            }
            Err(e) => {
                log::error!("remote connection failed: {e}");
                // The IO error text from `connect()` already carries the
                // validation / spawn detail; preserve it as the reason so the
                // banner can show it instead of a generic "disconnected".
                let reason = if e.kind() == std::io::ErrorKind::InvalidInput {
                    loom_app::app::DisconnectReason::InvalidTarget(e.to_string())
                } else if e.kind() == std::io::ErrorKind::NotFound {
                    loom_app::app::DisconnectReason::SshNotFound
                } else {
                    loom_app::app::DisconnectReason::SshSpawnFailed(e.to_string())
                };
                self.mark_disconnected_for_reconnect(reason);
            }
        }

        // Update window title
        if let Some(w) = &self.window {
            w.set_title(&format!(
                "{} [{}] (remote: {})",
                self.core.config.window.title, self.core.session_name, host
            ));
        }
    }

    /// Parse a `[user@]host[:ssh_port]` string and trigger the auto-connect
    /// flow: fire an async session query, then attach to whichever session
    /// `pick_auto_connect_session` picks (preferring last-remembered, then
    /// most-recent, then `"default"`). The palette stays open in loading
    /// state until the query result arrives.
    pub fn connect_remote_from_input(&mut self, input: &str) {
        // A saved `[[remote.hosts]]` entry typed by name or by its exact
        // host connects with that entry's ports, same as picking its row.
        let typed = input.trim();
        if let Some(saved) = self
            .core
            .config
            .remote
            .hosts
            .iter()
            .find(|h| h.name == typed || h.host == typed)
            .cloned()
        {
            self.start_remote_auto_connect(saved.host, saved.port, saved.ssh_port);
            return;
        }

        let target = match crate::remote_validate::parse_input(input, 22) {
            Ok(t) => t,
            Err(e) => {
                log::warn!("invalid remote host input: {input:?} — {e}");
                if let Some(palette) = &mut self.core.command_palette {
                    palette.remote_error = Some(("Input".to_string(), e.to_string()));
                }
                return;
            }
        };

        // Preserve the user@ prefix when the user supplied one, otherwise pass
        // the bare host to ssh (it will use the current OS username).
        let host_arg = match target.user {
            Some(u) => format!("{u}@{}", target.host),
            None => target.host,
        };
        // `host:N` in the prompt is the SSH port; the loomtty port comes from
        // a saved entry for this host when there is one.
        let port = self
            .core
            .config
            .remote
            .hosts
            .iter()
            .find(|h| h.host == host_arg)
            .map(|h| h.port)
            .unwrap_or(loom_protocol::transport::DEFAULT_REMOTE_PORT);
        self.start_remote_auto_connect(host_arg, port, target.ssh_port);
    }

    /// Common entry for `DirectConnect` palette rows and text-prompt input.
    /// Sets `pending_auto_connect`, fires `query_remote_sessions`, and
    /// flips the palette into loading state. The result handler picks
    /// the right session and calls `connect_remote_session`.
    pub fn start_remote_auto_connect(&mut self, host: String, port: u16, ssh_port: u16) {
        let preferred = self.core.last_session_for(&host, port);
        if let Some(palette) = &mut self.core.command_palette {
            palette.remote_loading = Some(host.clone());
            palette.remote_error = None;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        // host doubles as the display name here — the prompt has no other label.
        crate::connection::query_remote_sessions(&host, &host, port, ssh_port, tx);
        self.core.remote_query_rx = Some(rx);
        self.core.pending_auto_connect = Some(loom_app::app::PendingAutoConnect {
            host,
            port,
            ssh_port,
            preferred_session: preferred,
        });
    }

    /// Cycle to the next background connection slot.
    /// Build a flat ordered list of `(slot_id, session_name)` across all
    /// connection slots (current + backgrounded). Sessions are first-class
    /// regardless of which connection they live on — local and remote are
    /// equal citizens. Used by `cycle_session`.
    ///
    /// For background slots without a cached session list (palette never
    /// opened to query them), falls back to a single entry with that slot's
    /// last-active session name.
    fn flat_session_list(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();

        let current_slot = self.core.active_slot_id.clone();
        let mut bg_ids: Vec<String> = self.core.background_slots.keys().cloned().collect();
        bg_ids.sort();

        // Current slot — use cached_local_sessions if populated. Sort by name
        // for a stable cycle order: the server's SessionList response is sorted
        // by last_attached, which means the active session bubbles to the
        // front after each switch and the cycle would oscillate between the
        // last two sessions instead of advancing.
        if !self.core.cached_local_sessions.is_empty() {
            let mut names: Vec<String> = self
                .core
                .cached_local_sessions
                .iter()
                .map(|s| s.name.clone())
                .collect();
            names.sort();
            for n in names {
                out.push((current_slot.clone(), n));
            }
        } else {
            out.push((current_slot.clone(), self.core.session_name.clone()));
        }

        // Background slots — use cached_slot_sessions if populated, else the
        // slot's last-active session name as a single fallback entry. Same
        // stable-order treatment.
        for id in &bg_ids {
            if let Some(sessions) = self.core.cached_slot_sessions.get(id)
                && !sessions.is_empty()
            {
                let mut names: Vec<String> = sessions.iter().map(|s| s.name.clone()).collect();
                names.sort();
                for n in names {
                    out.push((id.clone(), n));
                }
            } else if let Some(slot) = self.core.background_slots.get(id) {
                out.push((id.clone(), slot.session_name.clone()));
            }
        }

        out
    }

    /// Cycle to the next (`+1`) or previous (`-1`) session across **all**
    /// connection slots. Local and remote sessions are treated equally —
    /// the cycle visits every session in turn, transparently switching
    /// connections behind the scenes when crossing slot boundaries.
    pub fn cycle_session(&mut self, direction: i32) {
        let list = self.flat_session_list();
        log::debug!(
            "cycle_session(dir={direction}): list={:?}\n  active_slot={} session={} pending={:?}\n  cached_local_sessions={:?}\n  bg_slots={:?}",
            list,
            self.core.active_slot_id,
            self.core.session_name,
            self.core.pending_session_name,
            self.core
                .cached_local_sessions
                .iter()
                .map(|s| &s.name)
                .collect::<Vec<_>>(),
            self.core.background_slots.keys().collect::<Vec<_>>(),
        );
        if list.len() < 2 {
            log::debug!("cycle_session: list len < 2, no-op");
            return;
        }
        let current_slot = self.core.active_slot_id.clone();
        // Honor any in-flight session switch the user already requested but
        // the server hasn't synced back yet. Otherwise rapid `i` presses keep
        // computing the cycle position from the stale, pre-switch session_name
        // and re-send SwitchSession to the same target indefinitely.
        let current_session = self
            .core
            .pending_session_name
            .clone()
            .unwrap_or_else(|| self.core.session_name.clone());
        let cur_idx = list
            .iter()
            .position(|(sid, sname)| sid == &current_slot && sname == &current_session)
            .unwrap_or(0);
        let n = list.len() as i32;
        let next_idx = (cur_idx as i32 + direction).rem_euclid(n) as usize;
        let (target_slot, target_session) = list[next_idx].clone();
        if target_slot == current_slot && target_session == current_session {
            return;
        }

        if target_slot != current_slot {
            self.switch_to_slot(&target_slot);
            // After restore, the slot resumes its own last-active session.
            // If the cycle target is a *different* session on that slot, ask
            // the server to switch within it.
            if self.core.session_name != target_session {
                self.core.pending_session_name = Some(target_session.clone());
                self.send(ClientMessage::SwitchSession {
                    session_name: target_session,
                });
            }
        } else {
            // Within the same slot — just switch the session. Mark the target
            // as pending so a subsequent press cycles forward instead of
            // re-asking the server for the same session.
            self.core.pending_session_name = Some(target_session.clone());
            self.send(ClientMessage::SwitchSession {
                session_name: target_session,
            });
        }
    }

    /// Delegate: Convert config preset_widths to layout ColumnWidth values.
    pub fn preset_widths(&self) -> Vec<loom_layout::column::ColumnWidth> {
        self.core.preset_widths()
    }

    /// Delegate: Send a message to the server.
    pub fn send(&self, msg: ClientMessage) {
        self.core.send(msg);
    }

    /// Delegate: Send a non-critical message (drops if queue full).
    pub fn send_lossy(&self, msg: ClientMessage) {
        self.core.send_lossy(msg);
    }

    /// Destroy GPU resources (atlas, etc.) before dropping the renderer.
    pub fn destroy_gpu_resources(&mut self) {
        if let (Some(atlas_gpu), Some(renderer)) =
            (self.glyph_atlas_gpu.as_mut(), self.renderer.as_ref())
        {
            renderer.destroy_atlas(atlas_gpu);
        }
        self.glyph_cache = None;
        self.glyph_atlas_gpu = None;
    }

    pub fn cell_dimensions(&self) -> (f32, f32) {
        if let Some(cache) = &self.glyph_cache {
            (cache.cell_width, cache.cell_height)
        } else {
            (8.0, 16.0)
        }
    }

    pub(crate) fn command_palette_viewport_size(&self) -> (f32, f32) {
        self.renderer
            .as_ref()
            .map(|r| {
                let (w, h) = r.surface_size();
                (w as f32, h as f32)
            })
            .unwrap_or((
                self.core.config.window.width as f32,
                self.core.config.window.height as f32,
            ))
    }

    pub(crate) fn command_palette_layout(&self) -> Option<CommandPaletteLayout> {
        let palette = self.core.command_palette.as_ref()?;
        let (_, vh) = self.command_palette_viewport_size();
        let (_, ch) = self.cell_dimensions();
        let (vw, _) = self.command_palette_viewport_size();

        let panel_w = (vw * 0.5)
            .max(Self::COMMAND_PALETTE_MIN_WIDTH)
            .min(vw - Self::COMMAND_PALETTE_EDGE_MARGIN);
        let panel_max_h = vh * Self::COMMAND_PALETTE_MAX_HEIGHT_RATIO;
        let panel_x = (vw - panel_w) / 2.0;
        let ui_line_h = self
            .ui_shaper
            .as_ref()
            .map(|s| s.borrow().line_height())
            .unwrap_or(ch);
        let row_h = ui_line_h + 4.0;
        // Must match the input row height used by PaletteComponent::paint
        // (`tokens::control_height_md(ui_line_h)`), plus the 1px separator below it.
        let input_row_h = crate::app::ui::tokens::control_height_md(ui_line_h) + 1.0;
        let visible_rows = ((panel_max_h - input_row_h) / row_h).floor().max(1.0) as usize;
        let entry_count = palette.filtered.len().min(visible_rows);
        let panel_h = input_row_h + entry_count as f32 * row_h + Self::COMMAND_PALETTE_BOTTOM_PAD;
        // Vertically center the palette the same way the settings
        // panel and paste dialog do — every modal in the chrome now
        // anchors at the viewport midpoint instead of the historical
        // "top-15%" position the palette used. `panel_y` is computed
        // AFTER `panel_h` because the palette's height is
        // entry-count-dependent.
        let panel_y = ((vh - panel_h) / 2.0).max(0.0);
        let text_x = panel_x + Self::COMMAND_PALETTE_INPUT_PAD_X;
        let text_y = panel_y + Self::COMMAND_PALETTE_INPUT_PAD_Y;
        let sep_y = panel_y + input_row_h;

        Some(CommandPaletteLayout {
            panel_x,
            panel_y,
            panel_w,
            panel_h,
            row_h,
            visible_rows,
            text_x,
            text_y,
            sep_y,
        })
    }

    /// Which command-palette filtered-row index the cursor currently sits on,
    /// derived from `last_mouse_pos` + the live palette layout. `None` when
    /// the palette is closed, the cursor is outside the row strip, or the
    /// hit row is non-selectable (a section header). Used by the chrome
    /// cache hash so hover-state changes invalidate the cache without
    /// requiring a stored field on `AppModel` that needs reset bookkeeping
    /// at every palette-close site.
    pub(crate) fn current_palette_hover(&self) -> Option<usize> {
        let palette = self.core.command_palette.as_ref()?;
        let layout = self.command_palette_layout()?;
        let (mx, my) = self.last_mouse_pos?;
        if mx < layout.panel_x || mx >= layout.panel_x + layout.panel_w {
            return None;
        }
        if my < layout.sep_y {
            return None;
        }
        let row_strip_offset = my - layout.sep_y;
        if row_strip_offset < 0.0 {
            return None;
        }
        let row_idx_in_visible = (row_strip_offset / layout.row_h).floor() as usize;
        if row_idx_in_visible >= layout.visible_rows {
            return None;
        }
        let scroll = self.command_palette_scroll_offset(layout.visible_rows);
        let row_idx = scroll + row_idx_in_visible;
        if row_idx >= palette.filtered.len() {
            return None;
        }
        let entry_idx = palette.filtered[row_idx];
        if !palette.entries[entry_idx].kind.is_selectable() {
            return None;
        }
        Some(row_idx)
    }

    /// Which context-menu row the cursor currently sits on. Returns
    /// `None` when the menu is hidden, the cursor is outside the menu
    /// rect, or the row is disabled. Used by the chrome cache hash so a
    /// row-boundary crossing invalidates the cache without a stored
    /// field.
    ///
    /// Routed through `ContextMenuComponent::capture` + `hover_index`
    /// so cache invalidation, paint, and hit-test all share one layout
    /// snapshot. This matters after Step 42: capture stores raw click
    /// coordinates and `anchored()` may edge-flip the menu at paint
    /// time when the click lands near the bottom or right viewport
    /// edge, so the pre-flip clamp this function used to do would
    /// hash against the wrong rectangle and leave stale hover.
    pub(crate) fn current_context_menu_hover(&self) -> Option<usize> {
        if !self.core.context_menu.visible {
            return None;
        }
        let (mx, my) = self.last_mouse_pos?;
        let cx = self.ui_context();
        let component = crate::app::ui::context_menu::ContextMenuComponent::capture(self, &cx)?;
        component.hover_index(mx, my, &cx)
    }

    /// Hit-id under the cursor for the settings panel, used by the
    /// chrome cache hash so cursor moves between interactive elements
    /// (close button / dropdown trigger / opacity steppers / "Open
    /// settings.toml" link) invalidate the cache and the declarative
    /// `.hover()` styles repaint each frame.
    ///
    /// Mirrors `current_context_menu_hover` /
    /// `current_paste_dialog_hover` / `current_palette_hover`. Returns
    /// the raw u64 hit_id rather than a typed enum because settings
    /// hits are flat (no per-item-index payload to thread through).
    /// `active_hit_id` projected through the same overlay gate as
    /// `current_settings_hover`. When an Overlay-tier popup is visible
    /// the Base layer's press tint must not light up — same shape as
    /// the hover suppression. Used by the cache hash and by the paint
    /// context so both are in lockstep.
    pub(crate) fn effective_active_hit_id(&self) -> Option<u64> {
        if self.core.context_menu.visible || self.core.command_palette.is_some() {
            return None;
        }
        self.active_hit_id
    }

    pub(crate) fn current_settings_hover(&self) -> Option<u64> {
        if !self.core.settings_panel_visible {
            return None;
        }
        // Suppress base-layer hover when an Overlay-layer popup is
        // visible: the popup occludes the panel, so styling a
        // settings element as hovered while the cursor is actually
        // over a popup row produces a phantom highlight underneath
        // the popup. Same gate also kills cache-thrashing — without
        // it every cursor move over the overlap area mutates the
        // hover hit_id and invalidates the chrome cache, causing a
        // full repaint per pointer-move event.
        if self.core.context_menu.visible || self.core.command_palette.is_some() {
            return None;
        }
        let (mx, my) = self.last_mouse_pos?;
        let (vw, vh) = self.command_palette_viewport_size();
        let key = (
            (mx.to_bits(), my.to_bits()),
            self.core.settings_category,
            true,
            (vw.to_bits(), vh.to_bits()),
        );
        // Hot path: the hover handler already ran a full layout pass
        // for this exact cursor position to compute the same hit_id.
        // Reuse that result here so we don't burn a second layout
        // pass per frame just to feed the chrome cache hash.
        if let Some(cache) = self.cached_settings_hover.get()
            && (
                cache.mouse_pos_bits,
                cache.category,
                cache.visible,
                cache.viewport_bits,
            ) == key
        {
            return cache.hit_id;
        }
        // Cold path: this fires when render runs before any
        // dispatch_ui_hover for the current cursor — for example,
        // when the panel was just opened, or after a category switch
        // without an intervening mouse move. Compute, populate the
        // cache for the next reader, return.
        let cx = self.ui_context();
        let component = crate::app::ui::settings_panel::SettingsPanelComponent::capture(self, &cx)?;
        let hit_id = component.hover_hit_id(mx, my, &cx);
        self.cached_settings_hover
            .set(Some(SettingsHoverCacheEntry {
                mouse_pos_bits: (mx.to_bits(), my.to_bits()),
                category: self.core.settings_category,
                visible: true,
                viewport_bits: (vw.to_bits(), vh.to_bits()),
                hit_id,
            }));
        hit_id
    }

    /// Which paste-dialog button (`Paste` / `Cancel`) the cursor is over.
    /// Derived from `last_mouse_pos` + the dialog geometry the capture
    /// step would compute. Returns `None` when no paste is pending or
    /// the cursor is outside both buttons.
    ///
    /// Same pattern as `current_palette_hover` and
    /// `current_context_menu_hover`. Used by the chrome cache hash so
    /// hover changes invalidate the cache; display reads hover via the
    /// declarative `.hover()` style on each button.
    pub(crate) fn current_paste_dialog_hover(&self) -> Option<loom_app::app::PasteButton> {
        self.core.pending_paste.as_ref()?;
        let (mx, my) = self.last_mouse_pos?;
        let (vw, vh) = self.command_palette_viewport_size();
        let (_, ch) = self.cell_dimensions();
        // Mirror `PasteDialogComponent::capture` + `build_tree` exactly:
        // dialog 60% × 40% centered, panel `.p(pad)` on all sides, body
        // is a `flex_col` whose last children are a `.flex_1()` spacer,
        // the button_row, then a `SPACE_2` trailing pad. So the
        // button_row sits at content_bottom − SPACE_2 − btn_h, full
        // content_w wide, with the two `btn_w` buttons centered with a
        // `pad` gap (`.justify_center().gap(pad)`).
        let dialog_w = vw * 0.6;
        let dialog_h = vh * 0.4;
        let dx = (vw - dialog_w) / 2.0;
        let dy = (vh - dialog_h) / 2.0;
        let pad = crate::app::ui::tokens::SPACE_4;
        let trailing = crate::app::ui::tokens::SPACE_2;
        let btn_w = 100.0_f32;
        let btn_h = crate::app::ui::tokens::control_height_lg(ch);
        let row_y = dy + dialog_h - pad - trailing - btn_h;
        if my < row_y || my >= row_y + btn_h {
            return None;
        }
        let content_w = dialog_w - pad * 2.0;
        let content_x = dx + pad;
        let row_total_w = btn_w * 2.0 + pad;
        let row_x = content_x + (content_w - row_total_w) / 2.0;
        let paste_left = row_x;
        let paste_right = row_x + btn_w;
        let cancel_left = paste_right + pad;
        let cancel_right = cancel_left + btn_w;
        if mx >= paste_left && mx < paste_right {
            Some(loom_app::app::PasteButton::Paste)
        } else if mx >= cancel_left && mx < cancel_right {
            Some(loom_app::app::PasteButton::Cancel)
        } else {
            None
        }
    }

    /// Which overview-action-bar button (`Close` / `Focus`) the cursor
    /// is over. Derived from `last_mouse_pos` + the bar geometry that
    /// `OverviewActionBarComponent` would build at paint time. Returns
    /// `None` when overview is closed, no pane is hovered, or the
    /// cursor is outside both buttons.
    ///
    /// Same pattern as `current_palette_hover` / `current_context_menu_hover`
    /// / `current_paste_dialog_hover` — the chrome cache hash hashes
    /// this value so a row-boundary crossing invalidates the cache,
    /// and display reads the live hover via `cx.is_hovered(hit_id)`.
    pub(crate) fn current_overview_action_hover(
        &self,
    ) -> Option<loom_app::app::OverviewActionHover> {
        if !self.core.overview.active {
            return None;
        }
        let bar =
            crate::app::ui::overview::overview_action_bar_data(self, self.overview_hovered_pane)?;
        let (mx, my) = self.last_mouse_pos?;
        if my < bar.bar_y || my >= bar.bar_y + bar.bar_h {
            return None;
        }
        // Layout: close_button (close_w) | 1px separator (no hit_id —
        // routes to HIT_ACTION_BAR via parent) | focus_button
        // (focus_w - 1.0). The separator pixel is intentionally
        // excluded from both Close and Focus ranges so the cache key
        // matches what the hit-test tree would return for that strip
        // (HIT_ACTION_BAR / `Background`, neither button).
        let close_left = bar.pane_x;
        let close_right = bar.pane_x + bar.close_w;
        let separator_right = close_right + 1.0;
        let focus_right = separator_right + (bar.focus_w - 1.0).max(0.0);
        if mx >= close_left && mx < close_right {
            Some(loom_app::app::OverviewActionHover::Close)
        } else if mx >= separator_right && mx < focus_right {
            Some(loom_app::app::OverviewActionHover::Focus)
        } else {
            None
        }
    }

    /// Which inline pane-tab (top-bar integrated mode) the cursor is
    /// over. Derived from `last_mouse_pos` + the pane-tab layout the
    /// top bar would compute. Returns `None` outside the tabs strip,
    /// or when tabs aren't rendered (side-bar mode, no panes).
    ///
    /// Same pattern as the other derive helpers — replaces the stored
    /// `App.hovered_pane_tab` field that was consumed only by the
    /// chrome cache key (display now reads hover declaratively via
    /// `cx.is_hovered(hit_id)` after Step 28).
    pub(crate) fn current_pane_tab_hover(&self) -> Option<u64> {
        if self.native_window_chrome {
            return None;
        }
        if !matches!(
            self.core.config.tabbar.position,
            loom_config::config::TabBarPosition::Integrated,
        ) {
            return None;
        }
        let (mx, my) = self.last_mouse_pos?;
        let (vw, vh) = self.command_palette_viewport_size();
        let (cw, ch) = self.cell_dimensions();
        let layout = self.top_bar_layout(vw, vh, cw, ch, self.ui_shaper.as_ref());
        if my < layout.bar_y || my >= layout.bar_y + layout.bar_height {
            return None;
        }
        // Clamp to the painted wrapper bounds — `pane_tabs::into_children`
        // clips each tab to `[visible_left, visible_left + visible_w)`
        // where visible_left = tab.x.max(tabs_start_x) and visible_w >
        // 0 is the visible portion. Matching the same bounds keeps the
        // cache hash and the painted hit_id in lockstep at the bar edge.
        let tabs = self.pane_tab_layouts(cw, layout.tabs_area_px, self.ui_shaper.as_ref());
        // Tabs strip starts at the session label's right edge; matches
        // what `top_bar::row_slots` computes.
        let tabs_start_x = layout.session_w;
        for tab in &tabs {
            let visible_left = tab.x.max(tabs_start_x);
            let visible_right = tab.x + tab.w;
            if visible_right <= visible_left {
                continue;
            }
            if mx >= visible_left && mx < visible_right {
                return Some(tab.pane_id);
            }
        }
        None
    }

    /// Which top-bar region the cursor is over. Same pattern as
    /// `current_pane_tab_hover` — derived at hash time so the
    /// display-side `cx.is_hovered(hit_id)` and the cache invalidation
    /// signal stay in lockstep without a stored field on `App`.
    pub(crate) fn current_top_bar_region_hover(&self) -> Option<loom_app::app::TopBarHoverRegion> {
        let (mx, my) = self.last_mouse_pos?;
        let (vw, vh) = self.command_palette_viewport_size();
        let (cw, ch) = self.cell_dimensions();
        let layout = self.top_bar_layout(vw, vh, cw, ch, self.ui_shaper.as_ref());
        if my < layout.bar_y || my >= layout.bar_y + layout.bar_height {
            return None;
        }
        // Top bar lays out: session label | pane-tabs strip |
        // workspace label | mode label. Walk from the right — fixed-
        // width slots first — and fall back to None if the cursor
        // sits on the pane-tabs middle.
        let mode_label = self.current_mode_label().0;
        let mode_w = crate::app::top_bar::measure(self.ui_shaper.as_ref(), &mode_label, cw);
        let mode_left = vw - mode_w;
        if mx >= mode_left {
            return Some(loom_app::app::TopBarHoverRegion::Mode);
        }
        let ws_label = self.workspace_indicator_label();
        if !ws_label.is_empty() {
            let ws_w = crate::app::top_bar::measure(self.ui_shaper.as_ref(), &ws_label, cw);
            let ws_left = mode_left - ws_w;
            if mx >= ws_left {
                return Some(loom_app::app::TopBarHoverRegion::Workspace);
            }
        }
        if mx < layout.session_w {
            return Some(loom_app::app::TopBarHoverRegion::Session);
        }
        None
    }

    pub fn compute_grid_size(&self) -> (u16, u16) {
        if let Some(cache) = &self.glyph_cache {
            let pad = self.core.total_inset();
            let vw = self.core.workspaces.view_size.width - pad;
            let vh = self.core.workspaces.view_size.height - pad;
            cache.grid_size(vw, vh)
        } else {
            (80, 24)
        }
    }

    /// Delegate: get animation configuration.
    pub(crate) fn anim_config(&self) -> AnimConfig {
        self.core.anim_config()
    }

    pub fn status_bar_height(&self) -> f32 {
        if self.native_window_chrome {
            return 0.0;
        }
        self.chrome_row_height()
    }

    fn chrome_row_height(&self) -> f32 {
        let cell_h = self
            .glyph_cache
            .as_ref()
            .map(|c| c.cell_height)
            .unwrap_or(self.core.config.font.size * 1.2);
        let padding = if let Some(px) = self.core.config.statusbar.height_padding {
            px
        } else {
            cell_h * self.core.config.statusbar.padding_ratio
        };
        cell_h + padding
    }

    /// Native windows put pane controls in AppKit chrome and use the entire
    /// content view for terminals; the custom hints row must not reserve space.
    pub fn hints_bar_height(&self) -> f32 {
        if self.native_window_chrome {
            0.0
        } else {
            self.chrome_row_height()
        }
    }

    /// Total vertical space occupied by chrome (status bar + hints bar).
    pub fn total_chrome_height(&self) -> f32 {
        self.status_bar_height() + self.hints_bar_height()
    }

    /// Total horizontal space consumed by the side tab bar, if any.
    /// Matches the `Fixed` size hint used by `TabBarComponent` so that
    /// `Border`'s `left` / `right` slot width equals this value.
    pub fn total_chrome_width(&self) -> f32 {
        if self.native_window_chrome {
            return 0.0;
        }
        match self.core.config.tabbar.position {
            loom_config::config::TabBarPosition::Integrated => 0.0,
            loom_config::config::TabBarPosition::Left
            | loom_config::config::TabBarPosition::Right => self.core.config.tabbar.width,
        }
    }

    pub fn status_bar_y(&self, window_height: f32) -> f32 {
        match self.core.config.statusbar.position {
            StatusBarPosition::Top => 0.0,
            StatusBarPosition::Bottom => window_height - self.status_bar_height(),
        }
    }

    pub fn content_origin_y(&self) -> f32 {
        match self.core.config.statusbar.position {
            StatusBarPosition::Top => self.status_bar_height(),
            StatusBarPosition::Bottom => 0.0,
        }
    }

    /// X origin of the terminal viewport — shifted right by the side
    /// tab bar's width when the tab bar is on the left, zero otherwise.
    pub fn content_origin_x(&self) -> f32 {
        if self.native_window_chrome {
            return 0.0;
        }
        match self.core.config.tabbar.position {
            loom_config::config::TabBarPosition::Left => self.core.config.tabbar.width,
            _ => 0.0,
        }
    }

    pub fn content_y_from_screen(&self, screen_y: f32) -> Option<f32> {
        let y = screen_y - self.content_origin_y();
        let content_h = self.core.workspaces.view_size.height;
        (y >= 0.0 && y < content_h).then_some(y)
    }

    /// Map an absolute screen X coordinate into terminal-local X, or
    /// `None` if the point is inside the side tab bar (or to its left/right).
    pub fn content_x_from_screen(&self, screen_x: f32, window_width: f32) -> Option<f32> {
        if self.native_window_chrome {
            return Some(screen_x);
        }
        match self.core.config.tabbar.position {
            loom_config::config::TabBarPosition::Integrated => Some(screen_x),
            loom_config::config::TabBarPosition::Left => {
                let x = screen_x - self.core.config.tabbar.width;
                (x >= 0.0).then_some(x)
            }
            loom_config::config::TabBarPosition::Right => {
                let bar_x = window_width - self.core.config.tabbar.width;
                (screen_x < bar_x).then_some(screen_x)
            }
        }
    }

    /// Rect of the side tab bar, if there is one, given the window size.
    ///
    /// Computed to exactly match what `Border::layout` produces when
    /// `build_ui` builds the chrome tree — i.e. the side bar starts
    /// below any top edge and ends above any bottom edge. Returns
    /// `None` when tabs are integrated into the status bar.
    #[cfg(test)]
    pub fn side_tab_bar_rect(
        &self,
        window_width: f32,
        window_height: f32,
    ) -> Option<(f32, f32, f32, f32)> {
        use loom_config::config::TabBarPosition;
        let w = match self.core.config.tabbar.position {
            TabBarPosition::Integrated => return None,
            TabBarPosition::Left | TabBarPosition::Right => self.core.config.tabbar.width,
        };
        // Vertical extent: `Border` resolves top then bottom first, so
        // the side edge starts after the top edge and ends before the
        // bottom edge — exactly matching the `total_chrome_height` split.
        let (y, h) = match self.core.config.statusbar.position {
            StatusBarPosition::Top => {
                let y = self.status_bar_height();
                let h = (window_height - self.total_chrome_height()).max(0.0);
                (y, h)
            }
            StatusBarPosition::Bottom => {
                let h = (window_height - self.total_chrome_height()).max(0.0);
                (0.0, h)
            }
        };
        let x = match self.core.config.tabbar.position {
            TabBarPosition::Left => 0.0,
            TabBarPosition::Right => (window_width - w).max(0.0),
            TabBarPosition::Integrated => unreachable!(),
        };
        Some((x, y, w, h))
    }

    /// Delegate: remember workspace pane.
    pub fn remember_workspace_pane(&mut self, workspace_idx: usize, pane_id: u64) {
        self.core.remember_workspace_pane(workspace_idx, pane_id);
    }

    /// Delegate: focus workspace pane local.
    pub fn focus_workspace_pane_local(&mut self, workspace_idx: usize, pane_id: u64) -> bool {
        self.core.focus_workspace_pane_local(workspace_idx, pane_id)
    }

    /// Delegate: write last session.
    pub fn write_last_session(&self) {
        self.core.write_last_session();
    }

    pub fn mark_disconnected_for_reconnect(&mut self, reason: loom_app::app::DisconnectReason) {
        // Tear down every modal that depends on a live server before
        // signalling disconnect:
        //   * paste_dialog → Confirm sends `Input` over `server_tx`
        //     which is about to become None, silently dropping the
        //     paste.
        //   * command_palette in remote-input mode → keystrokes
        //     route into the prompt buffer over the reconnecting
        //     banner where the user can't see them.
        //   * search_state → after reconnect the layout may differ;
        //     `search.pane_id` could reference a missing pane. Drop
        //     it through the scroll-restore path while the old grid
        //     is still live.
        //   * context_menu / settings_panel → no server dependency
        //     but neither is useful while disconnected.
        // App-level drag/selection state goes too, since mouse-up
        // may not reach us before reconnect repopulates the layout.
        self.enter_modal_close_peers(ModalKind::None);
        self.core.mark_disconnected_for_reconnect(reason);
        // The IO thread is gone — its cancel endpoint has no listener.
        self.connection_cancel = None;
        self.clear_render_caches();
    }

    /// User pressed Esc while a connection is still pending ("Connecting…"
    /// or "Reconnecting…"). Signals the IO thread to stop, clears any
    /// outstanding retry schedule, and falls back to a background slot if
    /// one exists so the app doesn't exit out from under the user.
    pub fn cancel_connection_attempt(&mut self) {
        if let Some(cancel) = &self.connection_cancel {
            cancel.notify_one();
        }
        // Whatever Disconnected(Cancelled) the IO thread will eventually
        // send lands on the old slot's channel — harmless either way — but
        // we short-circuit the retry loop now so the user doesn't see
        // "Reconnecting (2/10)" flash after they cancelled.
        self.core.reconnect_state = None;
        self.dismiss_halted_connection();
    }

    /// User pressed Esc on the halted-connection banner. Prefer to fall back
    /// to an existing background slot so a bad remote attempt doesn't take
    /// the whole app with it; only let the event loop wind down when there's
    /// nothing else to show.
    pub fn dismiss_halted_connection(&mut self) {
        self.core.last_disconnect_reason = None;
        if self.core.background_slots.is_empty() {
            return;
        }
        // Pick the most-recently-seen background slot. `background_slots` is
        // a HashMap so we sort the ids for determinism across runs, matching
        // how `flat_session_list` already orders them.
        let mut ids: Vec<String> = self.core.background_slots.keys().cloned().collect();
        ids.sort();
        if let Some(id) = ids.first() {
            let id = id.clone();
            self.switch_to_slot(&id);
        }
    }

    pub fn prepare_reconnect(&mut self) -> Option<ReconnectPlan> {
        use loom_app::app::ReconnectPlanDecision;
        match self.core.prepare_reconnect_plan()? {
            ReconnectPlanDecision::GaveUp => Some(ReconnectPlan {
                viewport: self.current_viewport(),
                should_exit: true,
            }),
            ReconnectPlanDecision::Try => {
                self.core.bump_reconnect_attempt();
                Some(ReconnectPlan {
                    viewport: self.current_viewport(),
                    should_exit: false,
                })
            }
        }
    }

    pub fn finish_reconnect_attempt(
        &mut self,
        result: std::io::Result<(
            crossbeam_channel::Sender<ClientMessage>,
            crossbeam_channel::Receiver<ServerEvent>,
            Arc<tokio::sync::Notify>,
        )>,
    ) {
        match result {
            Ok((tx, rx, cancel)) => {
                self.core.finish_reconnect_ok(tx, rx);
                self.connection_cancel = Some(cancel);
            }
            Err(e) => {
                log::warn!("reconnect failed: {e}");
                self.core.finish_reconnect_err();
            }
        }
    }

    pub fn current_viewport(&self) -> loom_protocol::codec::ClientHello {
        let (cell_width, cell_height) = self.cell_dimensions();
        let view = &self.core.workspaces.view_size;
        loom_protocol::codec::ClientHello {
            session_name: self.core.session_name.clone(),
            width: view.width as u32,
            height: view.height as u32,
            cell_width,
            cell_height,
        }
    }

    /// Invalidate cached rendering state for a pane (view + per-tile
    /// glyph and background caches). Cheap enough to call on every
    /// scroll / resize / selection change.
    ///
    /// Does NOT touch `image_atlas_entries` — those entries map atlas
    /// slots that are still valid as long as the underlying image data
    /// is. Dropping them on every routine invalidation would force
    /// re-uploads on every scroll. Use [`invalidate_pane_images`] when
    /// the pane or its images are actually being torn down.
    pub fn invalidate_pane_cache(&mut self, pane_id: u64) {
        self.cached_views.remove(&pane_id);
    }

    /// Drop atlas entries for inline images owned by `pane_id`. Called
    /// when a pane closes or its image set is invalidated upstream.
    /// `image_atlas_entries` is keyed `(pane_id, image_id)` so this
    /// only evicts entries for the targeted pane.
    pub fn invalidate_pane_images(&mut self, pane_id: u64) {
        self.image_atlas_entries
            .retain(|(pid, _), _| *pid != pane_id);
    }

    pub fn clear_render_caches(&mut self) {
        self.cached_views.clear();
        self.image_atlas_entries.clear();
        self.cached_ui_scene.clear();
        self.render_bufs.clear_scene_buffers();
        self.last_render_snapshot = None;
    }

    /// Tear down any in-flight mouse interaction (text selection,
    /// column / tile / scrollbar drag) before opening a modal that
    /// will visually occlude the surface where the drag started.
    /// Without this, `mouse_left_held` and the various `drag.*`
    /// states stay live: subsequent `CursorMoved` events extend the
    /// selection or commit a resize through the modal, finalising on
    /// mouse-release. Called from every modal-open site that runs the
    /// close-others discipline.
    pub fn cancel_pending_mouse_interactions(&mut self) {
        self.mouse_left_held = false;
        self.mouse_left_passthrough = false;
        self.drag.col_dragging = None;
        self.drag.tile_dragging = None;
        self.drag.scrollbar_dragging = None;
        self.drag.context_menu_scrollbar_dragging = None;
        // Deactivate any in-flight terminal selection drag too —
        // clearing `mouse_left_held` alone leaves `selection.active`
        // set, so the next mouse-up still triggers copy-on-select on
        // a selection the user thought was cancelled when the modal
        // opened. The selection range itself is preserved (only
        // `active` flips); copy intent is what we cancel.
        if let Some(sel) = self.core.selection.as_mut() {
            sel.active = false;
        }
    }

    pub fn schedule_redraw(&mut self) {
        self.pending_redraw = true;
    }

    /// Mark that we just wrote `settings.toml` ourselves so a
    /// near-immediate file-watcher tick is treated as our own echo
    /// instead of triggering `reload_config()`. Called by paths that
    /// persist a panel-driven edit; keeps the in-memory live preview
    /// from being clobbered by a re-parse of the file we just wrote.
    ///
    /// 500 ms is the suppression window — comfortably longer than any
    /// notify backend's debounce while short enough that a real
    /// external edit hitting the same window is implausible.
    pub fn suppress_next_config_reload(&mut self) {
        const SUPPRESS_WINDOW: Duration = Duration::from_millis(500);
        self.pending_self_config_write_deadline = Some(Instant::now() + SUPPRESS_WINDOW);
    }

    pub fn flush_pending_redraw(&mut self) {
        if !self.pending_redraw {
            return;
        }
        self.pending_redraw = false;
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Update client-side viewport/layout state immediately for interactive window resize.
    /// This keeps the UI visually in sync while deferring the expensive PTY resize.
    pub fn preview_resize(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        log::debug!("preview_resize: {}x{}", size.width, size.height);
        let chrome_h = self.total_chrome_height();
        let chrome_w = self.total_chrome_width();
        self.core.workspaces.resize_view(ViewSize {
            width: (size.width as f32 - chrome_w).max(0.0),
            height: (size.height as f32 - chrome_h).max(0.0),
        });
        self.snap_all_col_widths();
        let center_strategy = match self.core.config.layout.center_focused_column {
            loom_config::config::CenterStrategy::Always => {
                loom_layout::workspace::CenterStrategy::Always
            }
            loom_config::config::CenterStrategy::OnOverflow => {
                loom_layout::workspace::CenterStrategy::OnOverflow
            }
            loom_config::config::CenterStrategy::Never => {
                loom_layout::workspace::CenterStrategy::Never
            }
        };
        let current_vox = self.core.anim_mgr.view_offset_x.value() as f32;
        let t = self
            .core
            .workspaces
            .active_mut()
            .target_offset_for_active_with_strategy(center_strategy, current_vox);
        self.core.anim_mgr.view_offset_x.jump_to(t as f64);
    }

    /// Apply a deferred resize. Called once per frame from `new_events` so
    /// that multiple `WindowEvent::Resized` events within one frame are
    /// coalesced into a single expensive layout + PTY resize pass.
    pub fn apply_resize(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        use loom_protocol::message::ClientMessage;

        log::debug!("apply_resize: {}x{}", size.width, size.height);
        if let Some(renderer) = &mut self.renderer {
            let (surface_w, surface_h) = renderer.surface_size();
            if surface_w != size.width || surface_h != size.height {
                renderer.resize(size.width, size.height);
            }
        }
        self.preview_resize(size);
        for grid in self.core.pane_grids.values_mut() {
            grid.dirty = true;
        }
        self.clear_render_caches();
        let (cols, rows) = self.compute_grid_size();
        let (cw, ch) = self.cell_dimensions();
        let view = &self.core.workspaces.view_size;
        log::debug!("  sending Resize: {cols}x{rows} cells, {cw:.1}x{ch:.1} cell_px");
        self.send(ClientMessage::Resize {
            cols,
            rows,
            width: view.width as u32,
            height: view.height as u32,
            cell_width: cw,
            cell_height: ch,
        });
        self.schedule_redraw();
    }
}

#[cfg(target_os = "macos")]
fn apply_macos_window_config(window: &Window, config: &LoomConfig) {
    use loom_config::config::MacosOptionAsAlt;
    use winit::platform::macos::{OptionAsAlt, WindowExtMacOS};
    // The creation attribute forces NSWindowTabbingModePreferred in winit.
    // Set only the identifier here so explicit New Window requests stay independent.
    window.set_tabbing_identifier("loomtty");
    window.set_option_as_alt(match config.window.macos_option_as_alt {
        MacosOptionAsAlt::None => OptionAsAlt::None,
        MacosOptionAsAlt::Left => OptionAsAlt::OnlyLeft,
        MacosOptionAsAlt::Right => OptionAsAlt::OnlyRight,
        MacosOptionAsAlt::Both => OptionAsAlt::Both,
    });
    if config.theme.follows_system() {
        // Inherit the application appearance so winit delivers ThemeChanged.
        window.set_theme(None);
        return;
    }
    // Match native titlebar/traffic-light contrast to the terminal background.
    let [r, g, b, _] = loom_config::theme::ThemeConfig::parse_color(&config.theme.background);
    window.set_theme(Some(if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 {
        winit::window::Theme::Light
    } else {
        winit::window::Theme::Dark
    }));
}

#[cfg(test)]
mod tests_app_layout {
    use super::App;
    use loom_config::config::{LoomConfig, StatusBarPosition};
    use winit::dpi::PhysicalSize;

    #[cfg(target_os = "macos")]
    #[test]
    fn ui_inherits_terminal_font_without_retaining_raw_font_bytes() {
        let terminal = loom_render::shaper::TextShaper::new("Menlo");
        let init = super::UiFontInit {
            path: None,
            id: None,
            pixel_size: Some(24.0),
        };
        let mut ui = App::build_ui_shaper(&init, &terminal, 12.0, 2.0, 16.0, 31.0);
        assert!(ui.has_face());
        let glyphs = ui.shape("Loom");
        assert_eq!(glyphs.len(), 4);
        assert!(glyphs.iter().all(|g| g.glyph_id != 0 && g.x_advance > 0.0));
        assert_eq!(ui.font_id(), terminal.primary_font_id());
    }

    fn make_app(statusbar_position: StatusBarPosition) -> App {
        let mut config = LoomConfig::default();
        config.window.width = 900.0;
        config.window.height = 700.0;
        config.statusbar.position = statusbar_position;

        let mut app = App::new(config, "test-session");
        app.preview_resize(PhysicalSize::new(900, 700));
        app
    }

    #[test]
    fn content_y_from_screen_excludes_top_and_bottom_chrome() {
        let app = make_app(StatusBarPosition::Top);
        let top_bar_h = app.status_bar_height();
        let content_h = app.core.workspaces.view_size.height;

        assert_eq!(app.content_y_from_screen(top_bar_h + 10.0), Some(10.0));
        assert_eq!(app.content_y_from_screen(top_bar_h - 1.0), None);
        assert_eq!(
            app.content_y_from_screen(top_bar_h + content_h - 1.0),
            Some(content_h - 1.0)
        );
        assert_eq!(app.content_y_from_screen(top_bar_h + content_h + 1.0), None);
    }

    #[test]
    fn content_y_from_screen_excludes_bottom_status_and_hints_bars() {
        let app = make_app(StatusBarPosition::Bottom);
        let content_h = app.core.workspaces.view_size.height;

        assert_eq!(app.content_y_from_screen(10.0), Some(10.0));
        assert_eq!(
            app.content_y_from_screen(content_h - 1.0),
            Some(content_h - 1.0)
        );
        assert_eq!(app.content_y_from_screen(content_h + 1.0), None);
    }

    #[test]
    fn native_resize_sends_full_content_height_and_keeps_bottom_interactive() {
        use loom_protocol::message::ClientMessage;

        for position in [StatusBarPosition::Top, StatusBarPosition::Bottom] {
            let mut app = make_app(position);
            app.native_window_chrome = true;
            let (tx, rx) = crossbeam_channel::unbounded();
            app.core.server_tx = Some(tx);

            // AppKit has already removed its title/tab bar from inner_size.
            // Exercise successive resizes, including a Retina-sized surface.
            for (width, height) in [(900, 700), (1800, 1400), (800, 611)] {
                app.apply_resize(PhysicalSize::new(width, height));
                let view = &app.core.workspaces.view_size;
                assert_eq!((view.width, view.height), (width as f32, height as f32));
                assert_eq!(app.content_y_from_screen(0.0), Some(0.0));
                assert_eq!(
                    app.content_y_from_screen(height as f32 - 1.0),
                    Some(height as f32 - 1.0)
                );
                assert_eq!(app.content_y_from_screen(height as f32), None);
                let ClientMessage::Resize {
                    width: sent_width,
                    height: sent_height,
                    ..
                } = rx.try_recv().expect("resize reaches the server")
                else {
                    panic!("expected a Resize message");
                };
                assert_eq!((sent_width, sent_height), (width, height));
            }
        }
    }
}
