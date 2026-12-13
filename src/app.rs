//! The GPUI application: splash screen, editor shell, timeline, preview and
//! export dialog.

use crate::assets::{AssetCache, Peaks};
use crate::audio;
use crate::dirs;
use crate::export::{self, ExportEvent, ExportProgress, ExportSettings};
use crate::ff;
use crate::hw::{AudioCodec, Container, HwInfo, Quality, VideoCodec};
use crate::icons::Icon;
use crate::media::MediaKind;
use crate::model;
use crate::model::{
    BlendMode, BlurRegion, BlurShape, BlurType, ClipId, CropRect, EaseType, KeySyncMode,
    MotionRegion, MotionTrack, Project, TrackId, TrackKind, TransformKey, short_duration, timecode,
};
use crate::preview::PreviewWorker;
use crate::render::{ScaleFilter, TimelineRenderer, layout as clip_layout};
use crate::tracking;
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use gpui::prelude::*;
use gpui::{
    AnchoredPositionMode, AnyElement, AnyView, AnyWindowHandle, App, Bounds, Context, Corners, Div,
    DragMoveEvent, Entity, ExternalPaths, FileDropEvent, FocusHandle, ImageSource, KeyBinding,
    KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    PathBuilder, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, ScrollHandle, SharedString,
    Task, TitlebarOptions, Transformation, Window, WindowBounds, WindowControlArea, WindowId,
    WindowOptions, actions, anchored, canvas, div, img, linear_color_stop, linear_gradient, point,
    px, quad, radians, rgb, rgba, size,
};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

actions!(
    qdit,
    [
        PlayPause,
        SplitClip,
        DeleteClip,
        ImportMedia,
        ExportProject,
        SaveProject,
        OpenProject,
        NewProject,
        GoStart,
        GoEnd,
        StepBack,
        StepForward,
        ZoomIn,
        ZoomOut,
        ToggleFit,
        Undo,
        Redo,
        CopyKeys,
        PasteKeys,
        ToggleKeyTool,
    ]
);

pub const SPLASH_ART: &[u8] = include_bytes!("../assets/splash.webp");
pub const MASCOT_ART: &[u8] = include_bytes!("../assets/mascot.webp");
pub const ICON_ART: &[u8] = include_bytes!("../assets/icon-128.webp");

const HEADER_W: f32 = 148.0;
const RULER_H: f32 = 28.0;
const ROW_H: f32 = 60.0;
const TRANSPORT_H: f32 = 56.0;
const TAB_H: f32 = 30.0;
const TOOLBAR_H: f32 = 38.0;
const STATUSBAR_H: f32 = 28.0;
const TIMELINE_CHROME_H: f32 = TAB_H + TOOLBAR_H + RULER_H;
/// How close a drag has to get to the lanes edge before the timeline scrolls.
const AUTO_SCROLL_EDGE: f32 = 44.0;
/// Pixels the timeline moves per auto-scroll tick at full speed.
const AUTO_SCROLL_STEP: f32 = 16.0;
/// How long the pointer has to rest on an asset name before the full file name
/// overlay appears.
const NAME_OVERLAY_DELAY: Duration = Duration::from_millis(1250);
/// Quiet period after an audio-affecting edit before the mix is rebuilt.
const AUDIO_MIX_DEBOUNCE: Duration = Duration::from_millis(160);

/// Minimum time the launch artwork stays on screen.
const SPLASH_MIN: Duration = Duration::from_millis(1500);
const SPLASH_W: f32 = 900.0;
const INSPECTOR_W: f32 = 304.0;
const INSPECTOR_RAIL_W: f32 = 42.0;
const INSPECTOR_TABS_H: f32 = 32.0;

// Ice-blue palette matched to the splash artwork. Surfaces are pushed darker
// for contrast while accents stay soft and pastel.
const BG: u32 = 0x05080d;
const BG_STAGE: u32 = 0x030508;
const PANEL: u32 = 0x0b1119;
const PANEL_2: u32 = 0x121b26;
const PANEL_3: u32 = 0x1c2a3a;
const LINE: u32 = 0x2a3e53;
const TEXT: u32 = 0xf4f9ff;
const MUTED: u32 = 0xaec4d6;
const FAINT: u32 = 0x7d94aa;
const ACCENT: u32 = 0x8fe3f8;
const ACCENT_HI: u32 = 0xcbf4fe;
const DANGER: u32 = 0xff8f9b;
const AMBER: u32 = 0xf5cf98;
const GREEN: u32 = 0x93f2da;
const CYAN: u32 = 0xa8d4fb;
const VIOLET: u32 = 0xc9cdff;

// Auxiliary surfaces (checkerboards, timeline rows and clip bodies).
const CHECKER_A: u32 = 0x1f3142;
const CHECKER_B: u32 = 0x142230;
const ROW_EVEN: u32 = 0x070c12;
const ROW_ODD: u32 = 0x04080d;
const RULER_MAJOR: u32 = 0x4d6b85;
const VIDEO_CLIP: u32 = 0x0a1c2b;
const IMAGE_CLIP: u32 = 0x2a2015;
/// Clip body used when its source file cannot be found.
const MISSING_CLIP: u32 = 0x2b1218;

// Audacity-inspired waveform palette: slate track with a blue peak envelope
// and a brighter RMS core.
const WAVE_BG: u32 = 0x081823;
const WAVE_PEAK: u32 = 0x4f9fd6;
const WAVE_RMS: u32 = 0xaee7fb;
const WAVE_AXIS: u32 = 0x1f3b50;
/// Text/ink drawn on top of accent-filled controls.
const INK: u32 = 0x04121c;

fn with_alpha(color: u32, alpha: u8) -> gpui::Rgba {
    rgba((color << 8) | alpha as u32)
}

/// Wash a colour towards neutral grey.
///
/// Used for clips whose asset is still being cached: the timeline keeps its
/// layout but the colours drain away, so cached and ready clips are easy to
/// tell apart at a glance.
fn grayed(color: u32) -> u32 {
    let channels = [(color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff];
    let luma =
        0.2126 * channels[0] as f32 + 0.7152 * channels[1] as f32 + 0.0722 * channels[2] as f32;
    let mut out = 0u32;
    for channel in channels {
        let mixed = (luma * 0.85 + channel as f32 * 0.15) as u32;
        out = (out << 8) | mixed.min(0xff);
    }
    out
}

/// Panel surface.
fn glass(alpha: u8) -> gpui::Rgba {
    with_alpha(PANEL, alpha)
}

/// Raised chrome (title bar, tabs, dialogs).
fn glass_strong(alpha: u8) -> gpui::Rgba {
    with_alpha(PANEL_2, alpha)
}

/// Standard hairline.
fn line() -> gpui::Rgba {
    with_alpha(LINE, 0xff)
}

/// Softer hairline for quiet separators.
fn line_soft() -> gpui::Rgba {
    with_alpha(LINE, 0x99)
}

/// Flat control surface (ghost buttons, fields, chips).
fn ghost() -> gpui::Rgba {
    with_alpha(PANEL_2, 0xd6)
}

/// Hover state for flat controls.
fn ghost_hover() -> gpui::Rgba {
    with_alpha(PANEL_3, 0xf2)
}

fn accent_soft() -> gpui::Rgba {
    with_alpha(ACCENT, 0x22)
}

fn accent_line() -> gpui::Rgba {
    with_alpha(ACCENT, 0xaa)
}

#[derive(Default, Clone, Copy)]
struct Geometry {
    lanes: Bounds<Pixels>,
    view: Bounds<Pixels>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Move,
    TrimLeft,
    TrimRight,
    Scrub,
}

#[derive(Debug, Clone, Copy)]
struct DragState {
    kind: DragKind,
    clip: Option<ClipId>,
    track: Option<TrackId>,
    grab: f64,
    orig_start: f64,
    orig_end: f64,
}

#[derive(Debug, Clone, Copy)]
struct ContextMenu {
    clip: ClipId,
    x: f32,
    y: f32,
}

/// Rubber-band selection drag in the timeline lanes.
#[derive(Debug, Clone, Copy)]
struct Marquee {
    /// Anchor and current corner in content space: timeline seconds and pixels
    /// inside the lane stack. Content space keeps the box glued to the media it
    /// covers while the timeline auto-scrolls under the pointer.
    start: (f64, f32),
    current: (f64, f32),
    /// Pointer in window space, used to tell a click from a box selection and
    /// to keep scrolling while the pointer is parked near an edge.
    pointer: (f32, f32),
    pressed_at: (f32, f32),
    additive: bool,
    moved: bool,
    start_time: f64,
    /// Box selects keyframes rather than clips (keyframe tool).
    keys: bool,
}

#[derive(Debug, Clone)]
struct DropPreview {
    track: usize,
    time: f64,
    name: String,
    /// Media kind of the dragged file, so the indicator only ever appears on a
    /// track that can hold it.
    kind: MediaKind,
    /// Pointer in window space, so the timeline can keep scrolling while the
    /// pointer is parked near an edge.
    x: f32,
    y: f32,
}

/// A pointer resting on an asset name.
#[derive(Debug, Clone, Copy)]
struct KeyMenu {
    clip: ClipId,
    x: f32,
    y: f32,
}

/// Drag state for moving one or more selected keyframes.
#[derive(Debug, Clone)]
struct KeyDrag {
    grab_time: f64,
    /// Original key vectors for every clip touched by the drag. Rebuilding from
    /// these each move keeps the selected key indices stable.
    originals: Vec<(ClipId, Vec<TransformKey>)>,
    selected: Vec<(ClipId, usize)>,
    moved: bool,
    undo_pushed: bool,
}

/// Rubber-band rectangle while drawing a motion-tracking area.
#[derive(Debug, Clone, Copy)]
struct MotionDrag {
    start: (f32, f32),
    current: (f32, f32),
}

/// Editable key binding shown in the keybinds menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindAction {
    PlayPause,
    Split,
    Delete,
    Import,
    Export,
    Save,
    Open,
    New,
    GoStart,
    GoEnd,
    StepBack,
    StepForward,
    ZoomIn,
    ZoomOut,
    ToggleFit,
    Undo,
    Redo,
    CopyKeys,
    PasteKeys,
    KeyTool,
}

impl BindAction {
    pub fn id(self) -> &'static str {
        match self {
            BindAction::PlayPause => "play_pause",
            BindAction::Split => "split",
            BindAction::Delete => "delete",
            BindAction::Import => "import",
            BindAction::Export => "export",
            BindAction::Save => "save",
            BindAction::Open => "open",
            BindAction::New => "new",
            BindAction::GoStart => "go_start",
            BindAction::GoEnd => "go_end",
            BindAction::StepBack => "step_back",
            BindAction::StepForward => "step_forward",
            BindAction::ZoomIn => "zoom_in",
            BindAction::ZoomOut => "zoom_out",
            BindAction::ToggleFit => "toggle_fit",
            BindAction::Undo => "undo",
            BindAction::Redo => "redo",
            BindAction::CopyKeys => "copy_keys",
            BindAction::PasteKeys => "paste_keys",
            BindAction::KeyTool => "key_tool",
        }
    }

    pub const ALL: &'static [BindAction] = &[
        BindAction::PlayPause,
        BindAction::Split,
        BindAction::Delete,
        BindAction::Import,
        BindAction::Export,
        BindAction::Save,
        BindAction::Open,
        BindAction::New,
        BindAction::GoStart,
        BindAction::GoEnd,
        BindAction::StepBack,
        BindAction::StepForward,
        BindAction::ZoomIn,
        BindAction::ZoomOut,
        BindAction::ToggleFit,
        BindAction::Undo,
        BindAction::Redo,
        BindAction::CopyKeys,
        BindAction::PasteKeys,
        BindAction::KeyTool,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BindAction::PlayPause => "Play / pause",
            BindAction::Split => "Split at playhead",
            BindAction::Delete => "Delete selected",
            BindAction::Import => "Import media",
            BindAction::Export => "Export project",
            BindAction::Save => "Save project",
            BindAction::Open => "Open project",
            BindAction::New => "New project",
            BindAction::GoStart => "Go to start",
            BindAction::GoEnd => "Go to end",
            BindAction::StepBack => "Step back one second",
            BindAction::StepForward => "Step forward one second",
            BindAction::ZoomIn => "Zoom timeline in",
            BindAction::ZoomOut => "Zoom timeline out",
            BindAction::ToggleFit => "Cycle fit mode",
            BindAction::Undo => "Undo",
            BindAction::Redo => "Redo",
            BindAction::CopyKeys => "Copy keyframes",
            BindAction::PasteKeys => "Paste keyframes",
            BindAction::KeyTool => "Toggle keyframe tool",
        }
    }

    pub fn default_combo(self) -> &'static str {
        match self {
            BindAction::PlayPause => "space",
            BindAction::Split => "s",
            BindAction::Delete => "delete",
            BindAction::Import => "ctrl-i",
            BindAction::Export => "ctrl-e",
            BindAction::Save => "ctrl-s",
            BindAction::Open => "ctrl-o",
            BindAction::New => "ctrl-n",
            BindAction::GoStart => "home",
            BindAction::GoEnd => "end",
            BindAction::StepBack => "left",
            BindAction::StepForward => "right",
            BindAction::ZoomIn => "=",
            BindAction::ZoomOut => "-",
            BindAction::ToggleFit => "f",
            BindAction::Undo => "ctrl-z",
            BindAction::Redo => "ctrl-shift-z",
            BindAction::CopyKeys => "ctrl-c",
            BindAction::PasteKeys => "ctrl-v",
            BindAction::KeyTool => "k",
        }
    }

    pub fn binding(self, combo: &str) -> KeyBinding {
        let combo: &'static str = Box::leak(combo.to_string().into_boxed_str());
        // A hand-typed combo can be unparseable; fall back to the default so a
        // bad edit can never panic at keymap build time.
        let combo = if Keystroke::parse(combo).is_ok() {
            combo
        } else {
            self.default_combo()
        };
        match self {
            BindAction::PlayPause => KeyBinding::new(&combo, PlayPause, None),
            BindAction::Split => KeyBinding::new(&combo, SplitClip, None),
            BindAction::Delete => KeyBinding::new(&combo, DeleteClip, None),
            BindAction::Import => KeyBinding::new(&combo, ImportMedia, None),
            BindAction::Export => KeyBinding::new(&combo, ExportProject, None),
            BindAction::Save => KeyBinding::new(&combo, SaveProject, None),
            BindAction::Open => KeyBinding::new(&combo, OpenProject, None),
            BindAction::New => KeyBinding::new(&combo, NewProject, None),
            BindAction::GoStart => KeyBinding::new(&combo, GoStart, None),
            BindAction::GoEnd => KeyBinding::new(&combo, GoEnd, None),
            BindAction::StepBack => KeyBinding::new(&combo, StepBack, None),
            BindAction::StepForward => KeyBinding::new(&combo, StepForward, None),
            BindAction::ZoomIn => KeyBinding::new(&combo, ZoomIn, None),
            BindAction::ZoomOut => KeyBinding::new(&combo, ZoomOut, None),
            BindAction::ToggleFit => KeyBinding::new(&combo, ToggleFit, None),
            BindAction::Undo => KeyBinding::new(&combo, Undo, None),
            BindAction::Redo => KeyBinding::new(&combo, Redo, None),
            BindAction::CopyKeys => KeyBinding::new(&combo, CopyKeys, None),
            BindAction::PasteKeys => KeyBinding::new(&combo, PasteKeys, None),
            BindAction::KeyTool => KeyBinding::new(&combo, ToggleKeyTool, None),
        }
    }
}

/// A pointer resting on an asset name.
#[derive(Debug, Clone)]
struct NameHover {
    /// Clip whose name row is being hovered, so the overlay can be dropped if
    /// the selection (and with it the row) goes away under the pointer.
    clip: ClipId,
    /// Full file name to surface once the dwell time has passed.
    text: SharedString,
    /// Where the overlay is anchored, captured when the hover began.
    anchor: gpui::Point<Pixels>,
    started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetachedPanel {
    Preview,
    Timeline,
}

impl DetachedPanel {
    fn title(self) -> &'static str {
        match self {
            DetachedPanel::Preview => "Composition",
            DetachedPanel::Timeline => "Timeline",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum MenuAction {
    Import,
    Open,
    Save,
    SaveAsQdit,
    SaveAsJson,
    New,
    Export,
    Undo,
    Redo,
    Split,
    Delete,
    Settings,
    ZoomIn,
    ZoomOut,
    ToggleSnap,
    Duplicate,
    ToggleLoop,
    ResetTransform,
    CycleBlend,
    AddVideoTrack,
    AddAudioTrack,
    AddKey,
    RemoveKey,
    ToggleEase,
    ClearKeys,
    GoStart,
    GoEnd,
    BrightUp,
    BrightDown,
    ContrastUp,
    ContrastDown,
    SatUp,
    SatDown,
    ResetEffects,
    ShowComposition,
    ShowTimeline,
    DetachComposition,
    DetachTimeline,
    Rejoin,
    ToggleGizmoSnap,
    ToggleCull,
    ResetRenderView,
    ReplaceMedia,
    ProjectProperties,
    ViewProject,
    Integration,
    Keybinds,
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectorTab {
    Properties,
    Keyframes,
    Chroma,
    Motion,
    Blur,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectorDropdown {
    Blend,
    Ease,
    MotionEase,
    BlurType,
    BlurKernel,
}

/// Tools exposed by the inspector rail. The first group navigates panels;
/// the second group also arms a pointer mode on the camera view.
///
/// The rail is built from this list, so adding another tool only needs a
/// variant, a label/icon and its arm in `set_inspector_tool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectorTool {
    Select,
    Keys,
    Chroma,
    Motion,
    Pin,
    Blur,
}

impl InspectorTool {
    const ALL: [InspectorTool; 6] = [
        InspectorTool::Select,
        InspectorTool::Keys,
        InspectorTool::Chroma,
        InspectorTool::Motion,
        InspectorTool::Pin,
        InspectorTool::Blur,
    ];

    fn label(self) -> &'static str {
        match self {
            InspectorTool::Select => "Properties",
            InspectorTool::Keys => "Keyframes",
            InspectorTool::Chroma => "Chroma",
            InspectorTool::Motion => "Motion",
            InspectorTool::Pin => "Pin",
            InspectorTool::Blur => "Blur",
        }
    }

    fn icon(self) -> Icon {
        match self {
            InspectorTool::Select => Icon::Move,
            InspectorTool::Keys => Icon::Keyframe,
            InspectorTool::Chroma => Icon::Palette,
            InspectorTool::Motion => Icon::Bolt,
            InspectorTool::Pin => Icon::Magnet,
            InspectorTool::Blur => Icon::Adjust,
        }
    }

    fn tip(self) -> &'static str {
        match self {
            InspectorTool::Select => "Clip properties and transform",
            InspectorTool::Keys => "Transform and volume keyframes",
            InspectorTool::Chroma => "Chroma-key colour controls",
            InspectorTool::Motion => "Draw the motion-tracking area",
            InspectorTool::Pin => "Pick a point on the camera to stick a clip to",
            InspectorTool::Blur => "Draw and edit viewport blur masks",
        }
    }
}

/// Editable project-level fields shown by the properties tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectProp {
    Name,
    Width,
    Height,
    Fps,
    SampleRate,
    BackgroundAlpha,
    Crop,
}

#[derive(Debug, Clone)]
struct ProjectPropsEdit {
    field: ProjectProp,
    text: String,
}

/// A project loaded for read-only inspection, independent of the open editor
/// document.
struct ProjectViewer {
    path: PathBuf,
    project: Project,
    thumbnail: Option<Arc<RenderImage>>,
    thumbnail_bytes: usize,
}

#[derive(Clone)]
enum MenuEntry {
    Item(&'static str, &'static str, MenuAction),
    Sub(&'static str, Vec<MenuEntry>),
    /// The dynamically populated Open Recent submenu.
    RecentProjects,
    Separator,
}

enum SubmenuContent {
    Entries(Vec<MenuEntry>),
    Recent,
}

const MENU_BRAND_W: f32 = 176.0;
const MENU_W: f32 = 268.0;
const MENU_SUB_W: f32 = 238.0;
const MENU_ITEM_H: f32 = 26.0;
const MENU_SEP_H: f32 = 9.0;
const MENU_PAD: f32 = 4.0;
const MENU_TOP: f32 = 4.0;

const MENUS: [(&str, f32); 5] = [
    ("File", 48.0),
    ("Edit", 48.0),
    ("Composition", 96.0),
    ("View", 48.0),
    ("Help", 48.0),
];

fn menu_item_row(
    cx: &mut Context<Editor>,
    label: &'static str,
    shortcut: &'static str,
    action: MenuAction,
    id: (&'static str, usize),
    top_level: bool,
) -> AnyElement {
    let mut item = div()
        .id(id)
        .h(px(MENU_ITEM_H))
        .w_full()
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|style| style.bg(accent_soft()))
        .text_xs()
        .text_color(rgb(TEXT))
        .child(SharedString::from(label))
        .child(div().flex_1());
    if !shortcut.is_empty() {
        item = item.child(
            div()
                .px_1p5()
                .py(px(1.))
                .rounded_sm()
                .bg(ghost())
                .text_xs()
                .text_color(rgb(FAINT))
                .child(SharedString::from(shortcut)),
        );
    }
    if top_level {
        item = item.on_mouse_move(cx.listener(|this, _, _, cx| {
            if this.open_submenu.is_some() {
                this.open_submenu = None;
                cx.notify();
            }
        }));
    }
    item.on_mouse_down(
        MouseButton::Left,
        cx.listener(move |this, _, window, cx| {
            this.open_menu = None;
            this.open_submenu = None;
            this.run_menu_action(action, window, cx);
        }),
    )
    .into_any_element()
}

fn menu_submenu_row(
    cx: &mut Context<Editor>,
    label: &'static str,
    row: usize,
    is_open: bool,
) -> AnyElement {
    div()
        .id(("menu-sub", row))
        .h(px(MENU_ITEM_H))
        .w_full()
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .rounded_md()
        .cursor_pointer()
        .bg(if is_open {
            accent_soft()
        } else {
            rgba(0x00000000)
        })
        .hover(|style| style.bg(accent_soft()))
        .text_xs()
        .text_color(if is_open { rgb(ACCENT) } else { rgb(TEXT) })
        .child(SharedString::from(label))
        .child(div().flex_1())
        .child(Icon::ChevronRight.el(12.).text_color(rgb(FAINT)))
        .on_mouse_move(cx.listener(move |this, _, _, cx| {
            if this.open_submenu != Some(row) {
                this.open_submenu = Some(row);
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                this.open_submenu = if this.open_submenu == Some(row) {
                    None
                } else {
                    Some(row)
                };
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .into_any_element()
}

fn menu_entries(index: usize) -> Vec<MenuEntry> {
    use MenuAction::*;
    use MenuEntry::{Item, RecentProjects, Separator, Sub};
    match index {
        0 => vec![
            Item("Import Media…", "Ctrl+I", Import),
            Item("Open Project…", "Ctrl+O", Open),
            Item("Project Viewer…", "", ViewProject),
            RecentProjects,
            Item("Save Project", "Ctrl+S", Save),
            Sub(
                "Save As…",
                vec![
                    Item("Qdit Project…", "", SaveAsQdit),
                    Item("JSON Project…", "", SaveAsJson),
                ],
            ),
            Item("New Project", "Ctrl+N", New),
            Item("System Integration…", "", Integration),
            Separator,
            Item("Add to Render Queue…", "Ctrl+E", Export),
        ],
        1 => vec![
            Item("Undo", "Ctrl+Z", Undo),
            Item("Redo", "Ctrl+Shift+Z", Redo),
            Item("Keybinds…", "", Keybinds),
            Separator,
            Sub(
                "Clip",
                vec![
                    Item("Split at Playhead", "S", Split),
                    Item("Duplicate", "", Duplicate),
                    Item("Replace Media…", "", ReplaceMedia),
                    Item("Delete", "Del", Delete),
                    Separator,
                    Item("Toggle Repeat", "", ToggleLoop),
                    Item("Cycle Blend Mode", "", CycleBlend),
                    Item("Reset Transform", "", ResetTransform),
                ],
            ),
            Sub(
                "Animation",
                vec![
                    Item("Add / Update Keyframe", "", AddKey),
                    Item("Remove Keyframe", "", RemoveKey),
                    Item("Cycle Easing", "", ToggleEase),
                    Item("Clear Keyframes", "", ClearKeys),
                ],
            ),
        ],
        2 => vec![
            Item("Project Settings…", "", Settings),
            Item("Project Properties…", "", ProjectProperties),
            Separator,
            Sub(
                "Tracks",
                vec![
                    Item("New Video Track", "", AddVideoTrack),
                    Item("New Audio Track", "", AddAudioTrack),
                ],
            ),
            Sub(
                "Effects",
                vec![
                    Item("Brightness +", "", BrightUp),
                    Item("Brightness −", "", BrightDown),
                    Item("Contrast +", "", ContrastUp),
                    Item("Contrast −", "", ContrastDown),
                    Item("Saturation +", "", SatUp),
                    Item("Saturation −", "", SatDown),
                    Separator,
                    Item("Reset Effects", "", ResetEffects),
                ],
            ),
        ],
        3 => vec![
            Sub(
                "Panels",
                vec![
                    Item("Show Composition", "", ShowComposition),
                    Item("Show Timeline", "", ShowTimeline),
                    Separator,
                    Item("Detach Composition", "", DetachComposition),
                    Item("Detach Timeline", "", DetachTimeline),
                    Item("Rejoin Panels", "", Rejoin),
                ],
            ),
            Sub(
                "Zoom",
                vec![
                    Item("Zoom In", "", ZoomIn),
                    Item("Zoom Out", "", ZoomOut),
                    Item("Go to Start", "Home", GoStart),
                    Item("Go to End", "End", GoEnd),
                ],
            ),
            Separator,
            Item("Toggle Snapping", "", ToggleSnap),
            Item("Snap Gizmo to Frame", "", ToggleGizmoSnap),
            Item("Cull Off-Screen Layers", "", ToggleCull),
            Item("Reset Render View", "", ResetRenderView),
        ],
        4 => vec![
            Item("Keybinds…", "", Keybinds),
            Item("About Qdit", "", About),
        ],
        _ => vec![Item("About Qdit", "", About)],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GizmoMode {
    Move,
    Scale,
    Rotate,
    MorphX,
    MorphY,
    Skew,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlurDragMode {
    Draw,
    Move,
    Resize(usize),
}

#[derive(Debug, Clone, Copy)]
struct BlurDrag {
    mode: BlurDragMode,
    start_project: (f32, f32),
    region: BlurRegion,
    created: bool,
}

#[derive(Debug, Clone, Copy)]
struct GizmoDrag {
    clip: ClipId,
    mode: GizmoMode,
    start_pointer: (f32, f32),
    start_scale: f32,
    start_rotation: f32,
    start_offset: (f32, f32),
    start_skew: f32,
    start_morph_x: f32,
    start_morph_y: f32,
    center: (f32, f32),
    start_local: (f32, f32),
    start_half: (f32, f32),
    start_distance: f32,
    start_angle: f32,
}

#[derive(Debug, Clone, Copy)]
struct GizmoShape {
    center: (f32, f32),
    corners: [(f32, f32); 4],
    /// Left, right, top and bottom edge midpoints (morph handles).
    edge_mids: [(f32, f32); 4],
    top_mid: (f32, f32),
    knob: (f32, f32),
    skew_knob: (f32, f32),
    fit: (f32, f32, f32, f32),
    rotation: f32,
    skew_tan: f32,
    half: (f32, f32),
}

fn compute_gizmo_shape(
    bounds: Bounds<Pixels>,
    project_width: u32,
    project_height: u32,
    crop: (u32, u32, u32, u32),
    clip: &crate::model::Clip,
    sample: crate::model::TransformSample,
    view_zoom: f32,
    view_pan: (f32, f32),
) -> Option<GizmoShape> {
    let bw = f32::from(bounds.size.width);
    let bh = f32::from(bounds.size.height);
    let (crop_x, crop_y, crop_w, crop_h) = crop;
    if bw < 4.0
        || bh < 4.0
        || project_width == 0
        || project_height == 0
        || crop_w == 0
        || crop_h == 0
    {
        return None;
    }
    let project_aspect = crop_w as f32 / crop_h as f32;
    let container_aspect = bw / bh;
    let (mut fx, mut fy, mut fw, mut fh) = if container_aspect > project_aspect {
        let fh = bh;
        let fw = fh * project_aspect;
        (
            f32::from(bounds.origin.x) + (bw - fw) * 0.5,
            f32::from(bounds.origin.y),
            fw,
            fh,
        )
    } else {
        let fw = bw;
        let fh = fw / project_aspect;
        (
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y) + (bh - fh) * 0.5,
            fw,
            fh,
        )
    };
    let zoom = view_zoom.clamp(0.1, 12.0);
    let center_x = f32::from(bounds.origin.x) + bw * 0.5;
    let center_y = f32::from(bounds.origin.y) + bh * 0.5;
    let base_fx = fx;
    let base_fy = fy;
    fx = center_x + (base_fx - center_x) * zoom + view_pan.0;
    fy = center_y + (base_fy - center_y) * zoom + view_pan.1;
    fw *= zoom;
    fh *= zoom;
    let scale_factor = fw / crop_w as f32;
    let ((lx, ly, lw, lh), _) = clip_layout(
        clip.fit,
        clip.source_width,
        clip.source_height,
        project_width,
        project_height,
    );
    let rect = (
        fx + (lx as f32 - crop_x as f32) * scale_factor,
        fy + (ly as f32 - crop_y as f32) * scale_factor,
        lw as f32 * scale_factor,
        lh as f32 * scale_factor,
    );
    let sample = sample;
    let center = (
        rect.0 + rect.2 * 0.5 + sample.offset_x * fw,
        rect.1 + rect.3 * 0.5 + sample.offset_y * fh,
    );
    let theta = sample.rotation.to_radians();
    let cos = theta.cos();
    let sin = theta.sin();
    let skew_tan = sample.skew.to_radians().tan();
    let half_w = rect.2 * sample.scale * sample.morph_x.max(0.0) * 0.5;
    let half_h = rect.3 * sample.scale * sample.morph_y.max(0.0) * 0.5;
    let corner = |x: f32, y: f32| {
        let sx = x + y * skew_tan;
        (center.0 + sx * cos - y * sin, center.1 + sx * sin + y * cos)
    };
    let corners = [
        corner(-half_w, -half_h),
        corner(half_w, -half_h),
        corner(half_w, half_h),
        corner(-half_w, half_h),
    ];
    let top_mid = corner(0.0, -half_h);
    let edge_mids = [
        corner(-half_w, 0.0),
        corner(half_w, 0.0),
        top_mid,
        corner(0.0, half_h),
    ];
    let mut knob = corner(0.0, -half_h - 28.0);
    // Keep the handles reachable even when the clip fills the frame.
    knob.0 = knob.0.clamp(
        f32::from(bounds.origin.x) + 10.0,
        f32::from(bounds.origin.x) + bw - 10.0,
    );
    knob.1 = knob.1.clamp(
        f32::from(bounds.origin.y) + 10.0,
        f32::from(bounds.origin.y) + bh - 10.0,
    );
    let mut skew_knob = corner(0.0, half_h + 24.0);
    skew_knob.0 = skew_knob.0.clamp(
        f32::from(bounds.origin.x) + 10.0,
        f32::from(bounds.origin.x) + bw - 10.0,
    );
    skew_knob.1 = skew_knob.1.clamp(
        f32::from(bounds.origin.y) + 10.0,
        f32::from(bounds.origin.y) + bh - 10.0,
    );
    Some(GizmoShape {
        center,
        corners,
        edge_mids,
        top_mid,
        knob,
        skew_knob,
        fit: (fx, fy, fw, fh),
        rotation: sample.rotation,
        skew_tan,
        half: (half_w, half_h),
    })
}

struct TipView {
    text: SharedString,
}

impl Render for TipView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_lg()
            .bg(with_alpha(PANEL_2, 0xfa))
            .border_1()
            .border_color(line())
            .shadow_md()
            .text_xs()
            .text_color(rgb(TEXT))
            .child(self.text.clone())
    }
}

fn tooltip_for(text: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView {
    move |_, cx| {
        cx.new(|_| TipView {
            text: SharedString::from(text),
        })
        .into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualityChoice {
    Low,
    Medium,
    High,
    Ultra,
}

impl QualityChoice {
    fn quality(self) -> Quality {
        match self {
            QualityChoice::Low => Quality::Low,
            QualityChoice::Medium => Quality::Medium,
            QualityChoice::High => Quality::High,
            QualityChoice::Ultra => Quality::Ultra,
        }
    }
    fn label(self) -> &'static str {
        self.quality().label()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolutionChoice {
    Project,
    Uhd,
    FullHd,
    Hd,
}

impl ResolutionChoice {
    fn label(self) -> &'static str {
        match self {
            ResolutionChoice::Project => "Project",
            ResolutionChoice::Uhd => "4K",
            ResolutionChoice::FullHd => "1080p",
            ResolutionChoice::Hd => "720p",
        }
    }
}

#[derive(Debug, Clone)]
struct ExportUi {
    container: Container,
    video: VideoCodec,
    audio: AudioCodec,
    quality: QualityChoice,
    resolution: ResolutionChoice,
    scale: ScaleFilter,
    prefer_hardware: bool,
    include_audio: bool,
}

impl Default for ExportUi {
    fn default() -> Self {
        Self {
            container: Container::Mp4,
            video: VideoCodec::H264,
            audio: AudioCodec::Aac,
            quality: QualityChoice::High,
            resolution: ResolutionChoice::Project,
            scale: ScaleFilter::Lanczos,
            prefer_hardware: true,
            include_audio: true,
        }
    }
}

impl ExportUi {
    fn set_container(&mut self, container: Container) {
        self.container = container;
        let videos = container.video_codecs();
        if !videos.is_empty() && !videos.contains(&self.video) {
            self.video = container.default_video_codec();
        }
        let audios = container.audio_codecs();
        if !audios.contains(&self.audio) {
            self.audio = container.default_audio_codec();
        }
    }

    fn projected_size(&self, project: &Project) -> (u64, f64) {
        let (width, height) = match self.resolution {
            ResolutionChoice::Project => project.output_size(),
            ResolutionChoice::Uhd => (3840, 2160),
            ResolutionChoice::FullHd => (1920, 1080),
            ResolutionChoice::Hd => (1280, 720),
        };
        let fps = project.fps.clamp(1.0, 240.0) as f64;
        let quality_factor = match self.quality {
            QualityChoice::Low => 0.05,
            QualityChoice::Medium => 0.09,
            QualityChoice::High => 0.15,
            QualityChoice::Ultra => 0.24,
        };
        let codec_factor = match self.video {
            VideoCodec::H264 => 1.0,
            VideoCodec::Hevc => 0.65,
            VideoCodec::Av1 => 0.55,
            VideoCodec::Vp9 => 0.65,
            VideoCodec::ProRes => 8.0,
            VideoCodec::Mpeg4 => 0.9,
        };
        let has_video = !self.container.video_codecs().is_empty();
        let video_bps = if has_video {
            (width as f64 * height as f64 * fps * quality_factor * codec_factor)
                .clamp(800_000.0, 120_000_000.0)
        } else {
            0.0
        };
        let audio_bps = if self.include_audio && !self.container.audio_codecs().is_empty() {
            match self.audio {
                AudioCodec::Aac | AudioCodec::Mp3 => 192_000.0,
                AudioCodec::Opus => 160_000.0,
                AudioCodec::Flac => 700_000.0,
                AudioCodec::PcmS16 => 1_536_000.0,
            }
        } else {
            0.0
        };
        let duration = project.duration().max(0.0);
        let total_bps = video_bps + audio_bps;
        let bytes = ((total_bps * duration / 8.0) * 1.03) as u64;
        (bytes, total_bps)
    }

    fn settings(&self, output: PathBuf, project: &Project) -> ExportSettings {
        let resolution = match self.resolution {
            ResolutionChoice::Project => None,
            ResolutionChoice::Uhd => Some((3840, 2160)),
            ResolutionChoice::FullHd => Some((1920, 1080)),
            ResolutionChoice::Hd => Some((1280, 720)),
        };
        ExportSettings {
            output,
            container: self.container,
            video: self.video,
            audio: self.audio,
            quality: self.quality.quality(),
            prefer_hardware: self.prefer_hardware,
            resolution,
            fps: Some(project.fps),
            range: None,
            include_audio: self.include_audio,
            scale: self.scale,
        }
    }
}

enum UiMsg {
    HwReady(Arc<HwInfo>, bool),
    HwVerified,
    AssetReady(
        PathBuf,
        Arc<crate::assets::Asset>,
        bool,
        Option<(TrackId, f64)>,
    ),
    AssetCached(PathBuf),
    AssetFailed(PathBuf, String),
    ReplacePicked(ClipId, Option<PathBuf>),
    ReplaceReady(ClipId, PathBuf, Arc<crate::assets::Asset>),
    ReplaceFailed(PathBuf, String),
    InspectPicked(Option<PathBuf>),
    InspectReady(PathBuf, Result<(Project, Option<Vec<u8>>), String>),
    MotionReady(ClipId, PathBuf, u64, Result<MotionTrack, String>),
    ImportPicked(Vec<PathBuf>),
    ExportPicked(Option<PathBuf>),
    ProjectPicked(Option<PathBuf>),
    ProjectSaved(PathBuf, String),
    ProjectSavePicked(Option<PathBuf>),
    AudioReady(u64, Option<audio::RenderedAudio>),
    /// The playback thread has rendered its first frame and is waiting for the
    /// audio device before it starts pacing frames.
    PlaybackAudio {
        clock: Arc<audio::PlaybackClock>,
        start: f64,
        stop: Arc<AtomicBool>,
        ready: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
    },
    Ram(u64, u64, u64),
    Export(ExportEvent),
}

struct ExportRun {
    cancel: Arc<AtomicBool>,
    progress: Option<ExportProgress>,
    preview: Option<Arc<RenderImage>>,
    output: Option<PathBuf>,
    log: String,
    done: Option<String>,
    failed: Option<String>,
}

pub struct Editor {
    focus: FocusHandle,
    project: Project,
    assets: Arc<AssetCache>,
    thumbs: HashMap<PathBuf, Arc<RenderImage>>,
    filmstrips: HashMap<PathBuf, Vec<Arc<RenderImage>>>,
    logo: Option<Arc<RenderImage>>,
    splash_art: Option<Arc<RenderImage>>,
    hw: Option<Arc<HwInfo>>,
    hw_badge: String,
    splash: bool,
    splash_started: Instant,
    splash_status: String,
    status: String,
    error: Option<String>,
    playhead: f64,
    playing: bool,
    /// A play request is waiting for the first frame to be rendered.
    pending_play: bool,
    play_stop: Option<Arc<AtomicBool>>,
    play_rx: Option<Receiver<(Vec<u8>, f64, u32, u32)>>,
    selection: Vec<ClipId>,
    pps: f32,
    scroll: f32,
    fps_edit: Option<String>,
    drag: Option<DragState>,
    drag_undo: bool,
    snap_enabled: bool,
    marquee: Option<Marquee>,
    context_menu: Option<ContextMenu>,
    gizmo_drag: Option<GizmoDrag>,
    gizmo_undo: bool,
    gizmo_changed: bool,
    gizmo_geom: Rc<RefCell<Bounds<Pixels>>>,
    blur_draw_mode: bool,
    blur_drag: Option<BlurDrag>,
    blur_undo: bool,
    drop_preview: Option<DropPreview>,
    /// Asset name the pointer is resting on, with the moment it arrived.
    name_hover: Option<NameHover>,
    /// Full file name overlay currently on screen, anchored at the pointer.
    name_overlay: Option<(SharedString, gpui::Point<Pixels>)>,
    show_preview: bool,
    show_timeline: bool,
    timeline_height: f32,
    splitter_drag: bool,
    detached_panel: Option<DetachedPanel>,
    detached_window: Option<AnyWindowHandle>,
    render_window_id: Option<WindowId>,
    open_menu: Option<usize>,
    open_submenu: Option<usize>,
    color_picker: Option<ColorPicker>,
    color_eyedropper: bool,
    color_drag: Option<usize>,
    color_slider_bounds: Rc<RefCell<[Bounds<Pixels>; 4]>>,
    picker_hover_pos: Option<gpui::Point<Pixels>>,
    picker_hover_color: Option<[u8; 3]>,
    undo_stack: Vec<Project>,
    redo_stack: Vec<Project>,
    /// Keyframe editing tool: selects and moves keys in the timeline.
    key_tool: bool,
    /// Selected keyframes as (clip, index into that clip's key vector).
    selected_keys: Vec<(ClipId, usize)>,
    /// Keyframes copied from the timeline, stored relative to the earliest one.
    key_clipboard: Vec<(f64, TransformKey)>,
    key_menu: Option<KeyMenu>,
    key_drag: Option<KeyDrag>,
    key_sync_master: Option<ClipId>,
    key_sync_mode: KeySyncMode,
    /// Motion-tracking area being drawn on the camera.
    motion_draw_mode: bool,
    motion_drag: Option<MotionDrag>,
    /// Clips whose motion tracking is still running in the background, with
    /// the token of the newest request so stale results are ignored.
    motion_tracking: HashMap<ClipId, u64>,
    motion_token: u64,
    /// Target clip and point used by "stick selected".
    stick_target: Option<ClipId>,
    stick_point: Option<(f32, f32)>,
    stick_pick: bool,
    show_keybinds: bool,
    keybind_capture: Option<usize>,
    keybinds: Vec<(BindAction, String)>,
    keybind_scroll: ScrollHandle,
    recents: Vec<RecentProject>,
    recent_thumbs: HashMap<PathBuf, Arc<RenderImage>>,
    /// Project whose first rendered frame should become the recent thumbnail.
    pending_recent_thumb: Option<PathBuf>,
    message_box: Option<MessageBox>,
    pending_assets: HashSet<PathBuf>,
    /// Media paths referenced by the project whose files are gone (or cannot
    /// be read), so the timeline can flag them and offer a relink.
    missing_assets: HashSet<PathBuf>,
    loading_total: usize,
    loading_done: usize,
    resume_after_loading: bool,
    spinner_phase: usize,
    last_spin: Instant,
    preview: Option<Arc<RenderImage>>,
    preview_blur: Option<Arc<RenderImage>>,
    /// Images that are no longer drawn but still live in GPUI's sprite atlas,
    /// with the number of polls left before they can be dropped.
    retired_images: Vec<(u8, Arc<RenderImage>)>,
    /// Hover state of the cache counter and of its detail panel, so the panel
    /// stays open while the pointer travels from one to the other.
    cache_hover_label: bool,
    cache_hover_panel: bool,
    cache_details_scroll: ScrollHandle,
    /// Snapshot taken when the panel opens; sizes only change on import, and
    /// re-reading every file size each frame would be pointless syscalls.
    cache_footprints: Vec<crate::assets::AssetFootprint>,
    preview_dest: Rc<RefCell<Bounds<Pixels>>>,
    preview_bounds: Rc<RefCell<Bounds<Pixels>>>,
    preview_size: (u32, u32),
    preview_worker: PreviewWorker,
    preview_applied: u64,
    preview_reset: bool,
    last_preview_key: Option<(u64, i64, bool)>,
    /// Revision and frame index of the preview currently on screen, so playback
    /// can wait for the start frame instead of starting on a stale one.
    preview_shown: Option<(u64, i64)>,
    geometry: Rc<RefCell<Geometry>>,
    ui_tx: Sender<UiMsg>,
    ui_rx: Receiver<UiMsg>,
    export_ui: ExportUi,
    show_export: bool,
    show_settings: bool,
    /// Human-readable project property editor.
    show_props: bool,
    props_edit: Option<ProjectPropsEdit>,
    /// OS integration consent and status.
    show_integration: bool,
    integration_file_assoc: bool,
    integration_thumbnail: bool,
    integration_prompted: bool,
    integration_message: Option<String>,
    /// Read-only viewer for a project file picked from disk.
    project_viewer: Option<ProjectViewer>,
    settings_size_edit: Option<String>,
    settings_crop_edit: Option<String>,
    settings_asset_dropdown: bool,
    settings_asset_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    export_run: Option<ExportRun>,
    project_path: Option<PathBuf>,
    revision: u64,
    audio_child: Option<Child>,
    audio_cache: Option<(PathBuf, u64)>,
    audio_levels: Option<(Arc<audio::AudioLevels>, u64)>,
    meter_db: [f32; 4],
    meter_width: f32,
    default_background: [u8; 3],
    default_background_alpha: u8,
    meter_height: Rc<RefCell<f32>>,
    meter_drag: Option<(f32, f32)>,
    audio_mixing: bool,
    /// Coalesces bursts of edits into one audio mix instead of mixing after
    /// every keypress or slider step.
    audio_mix_due: Option<Instant>,
    preview_zoom: f32,
    preview_pan: (f32, f32),
    preview_pan_drag: Option<(f32, f32)>,
    gizmo_snap: bool,
    vscroll: f32,
    vscroll_drag: Option<f32>,
    hscroll_drag: Option<f32>,
    inspector_scroll: ScrollHandle,
    inspector_drag: Option<(f32, f32)>,
    timeline_pan: Option<(f32, f32)>,
    inspector_tab: InspectorTab,
    inspector_dropdown: Option<InspectorDropdown>,
    blend_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    ease_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    motion_ease_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    blur_type_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    blur_kernel_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    blur_panel_type_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    blur_panel_kernel_anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
    ram_mb: Option<(u64, u64, u64)>,
    initial_files: Vec<PathBuf>,
    restore_done: bool,
    startup_ready: bool,
    _poll_task: Task<()>,
    _playback_task: Task<()>,
}

fn f32_of(p: Pixels) -> f32 {
    p.into()
}

/// Map a source-normalised point through a clip's fit and transform into
/// project-normalised coordinates.
fn source_to_project_point(
    clip: &crate::model::Clip,
    sample: crate::model::TransformSample,
    project_width: u32,
    project_height: u32,
    point: (f32, f32),
) -> (f32, f32) {
    let ((lx, ly, lw, lh), _) = clip_layout(
        clip.fit,
        clip.source_width,
        clip.source_height,
        project_width,
        project_height,
    );
    let pw = project_width.max(1) as f32;
    let ph = project_height.max(1) as f32;
    let center_x = lx as f32 + lw as f32 * 0.5 + sample.offset_x * pw;
    let center_y = ly as f32 + lh as f32 * 0.5 + sample.offset_y * ph;
    let local_x = (point.0 - 0.5) * lw as f32 * sample.scale.max(0.0) * sample.morph_x.max(0.0);
    let local_y = (point.1 - 0.5) * lh as f32 * sample.scale.max(0.0) * sample.morph_y.max(0.0);
    let sheared_x = local_x + local_y * sample.skew.to_radians().tan();
    let (sin, cos) = sample.rotation.to_radians().sin_cos();
    (
        (center_x + sheared_x * cos - local_y * sin) / pw,
        (center_y + sheared_x * sin + local_y * cos) / ph,
    )
}

fn motion_region_quad(
    clip: &crate::model::Clip,
    sample: crate::model::TransformSample,
    project_width: u32,
    project_height: u32,
    region: MotionRegion,
) -> [(f32, f32); 4] {
    let point = |x, y| source_to_project_point(clip, sample, project_width, project_height, (x, y));
    [
        point(region.x, region.y),
        point(region.x + region.w, region.y),
        point(region.x + region.w, region.y + region.h),
        point(region.x, region.y + region.h),
    ]
}

/// Inverse of [`source_to_project_point`].
fn project_to_source_point(
    clip: &crate::model::Clip,
    sample: crate::model::TransformSample,
    project_width: u32,
    project_height: u32,
    point: (f32, f32),
) -> (f32, f32) {
    let ((lx, ly, lw, lh), _) = clip_layout(
        clip.fit,
        clip.source_width,
        clip.source_height,
        project_width,
        project_height,
    );
    let pw = project_width.max(1) as f32;
    let ph = project_height.max(1) as f32;
    let center_x = lx as f32 + lw as f32 * 0.5 + sample.offset_x * pw;
    let center_y = ly as f32 + lh as f32 * 0.5 + sample.offset_y * ph;
    let px = point.0 * pw - center_x;
    let py = point.1 * ph - center_y;
    let (sin, cos) = sample.rotation.to_radians().sin_cos();
    let rotated_x = px * cos + py * sin;
    let rotated_y = -px * sin + py * cos;
    let local_x = rotated_x - rotated_y * sample.skew.to_radians().tan();
    let denom_x = lw as f32 * sample.scale.max(1e-4) * sample.morph_x.max(1e-4);
    let denom_y = lh as f32 * sample.scale.max(1e-4) * sample.morph_y.max(1e-4);
    (local_x / denom_x + 0.5, rotated_y / denom_y + 0.5)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

fn rgb_to_hsv(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = rgb[0] as f32 / 255.0;
    let g = rgb[1] as f32 / 255.0;
    let b = rgb[2] as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d <= 1e-6 {
        0.0
    } else if max == r {
        (((g - b) / d) % 6.0) / 6.0
    } else if max == g {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    let s = if max <= 1e-6 { 0.0 } else { d / max };
    (h.rem_euclid(1.0), s, max)
}

fn rgb_u32(rgb: [u8; 3]) -> u32 {
    (rgb[0] as u32) << 16 | (rgb[1] as u32) << 8 | rgb[2] as u32
}

/// Compact waveform band drawn over a video thumbnail that has audio.
///
/// The bottom strip fades from transparent to a dark tint so the filmstrip
/// remains visible, while a pastel waveform keeps the audio readable on any
/// thumbnail colour.
#[allow(clippy::too_many_arguments)]
fn paint_video_waveform(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    peaks: &Peaks,
    source_in: f64,
    duration: f64,
    speed: f32,
    repeat: bool,
    source_duration: f64,
    visible: (f32, f32),
) {
    let bw = f32::from(bounds.size.width);
    let bh = f32::from(bounds.size.height);
    if bw < 4.0 || bh < 8.0 || peaks.bin_secs <= 0.0 || duration <= 0.0 {
        return;
    }
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let strip_h = (bh * 0.36).clamp(12.0, 20.0);
    let strip_top = oy + bh - strip_h - 1.0;
    let strip_bg = linear_gradient(
        180.0,
        linear_color_stop(rgba(0x00000000), 0.0),
        linear_color_stop(with_alpha(BG_STAGE, 0xb4), 1.0),
    );
    window.paint_quad(quad(
        Bounds {
            origin: point(px(ox), px(strip_top)),
            size: size(px(bw), px(strip_h)),
        },
        px(0.),
        strip_bg,
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));
    window.paint_quad(quad(
        Bounds {
            origin: point(px(ox), px(strip_top)),
            size: size(px(bw), px(1.)),
        },
        px(0.),
        with_alpha(ACCENT, 0x55),
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));

    let source_at = |x: f32| -> f64 {
        let elapsed = ((x / bw) as f64) * duration;
        let source = source_in + elapsed * speed as f64;
        if repeat && source_duration > 0.001 {
            source.rem_euclid(source_duration)
        } else {
            source
        }
    };
    let bin_at = |x: f32| -> usize { ((source_at(x) / peaks.bin_secs).max(0.0)) as usize };
    let center = strip_top + strip_h * 0.5;
    let amp = (strip_h * 0.5 - 1.5).max(1.0);
    // Only the columns the timeline can show: the rest are clipped anyway.
    let visible_hi = (visible.1 - ox).min(bw - 2.0);
    let mut x = 2.0 + ((visible.0 - ox - 2.0).max(0.0)).ceil();
    while x < bw - 2.0 && x < visible_hi {
        let start = bin_at(x);
        let end = bin_at(x + 1.0).max(start + 1);
        let mut lo = 0.0f32;
        let mut hi = 0.0f32;
        let mut rms = 0.0f32;
        for index in start..end {
            if let Some(bin) = peaks.left.get(index) {
                lo = lo.min(bin.min_f32());
                hi = hi.max(bin.max_f32());
                rms = rms.max(bin.rms_f32());
            }
            if let Some(bin) = peaks.right.get(index) {
                lo = lo.min(bin.min_f32());
                hi = hi.max(bin.max_f32());
                rms = rms.max(bin.rms_f32());
            }
        }
        let peak_h = ((hi - lo) * amp).max(0.0);
        if peak_h > 0.3 {
            window.paint_quad(quad(
                Bounds {
                    origin: point(px(ox + x), px(center + lo * amp)),
                    size: size(px(1.0), px(peak_h)),
                },
                px(0.),
                with_alpha(ACCENT, 0xdd),
                px(0.),
                rgba(0x00000000),
                Default::default(),
            ));
        }
        let rms_h = (rms * amp * 2.0).max(0.0);
        if rms_h > 0.3 {
            window.paint_quad(quad(
                Bounds {
                    origin: point(px(ox + x), px(center - rms * amp)),
                    size: size(px(1.0), px(rms_h)),
                },
                px(0.),
                with_alpha(ACCENT_HI, 0xee),
                px(0.),
                rgba(0x00000000),
                Default::default(),
            ));
        }
        x += 1.0;
    }
}

/// Modern gizmo building blocks: a soft glow outline, a dark rounded handle
/// with a bright rim and a coloured core. Keeping all three preview gizmos on
/// the same visual language makes them read as one system.
fn paint_gizmo_outline(
    window: &mut Window,
    points: &[(f32, f32)],
    closed: bool,
    color: gpui::Rgba,
    width: f32,
) {
    if points.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(point(px(points[0].0), px(points[0].1)));
    for point_value in &points[1..] {
        builder.line_to(point(px(point_value.0), px(point_value.1)));
    }
    if closed {
        builder.close();
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_gizmo_ellipse(
    window: &mut Window,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    color: gpui::Rgba,
    width: f32,
) {
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let k = 0.552_284_8;
    let mut path = PathBuilder::stroke(px(width));
    path.move_to(point(px(cx), px(cy - ry)));
    path.cubic_bezier_to(
        point(px(cx + rx), px(cy)),
        point(px(cx + rx * k), px(cy - ry)),
        point(px(cx + rx), px(cy - ry * k)),
    );
    path.cubic_bezier_to(
        point(px(cx), px(cy + ry)),
        point(px(cx + rx), px(cy + ry * k)),
        point(px(cx + rx * k), px(cy + ry)),
    );
    path.cubic_bezier_to(
        point(px(cx - rx), px(cy)),
        point(px(cx - rx * k), px(cy + ry)),
        point(px(cx - rx), px(cy + ry * k)),
    );
    path.cubic_bezier_to(
        point(px(cx), px(cy - ry)),
        point(px(cx - rx), px(cy - ry * k)),
        point(px(cx - rx * k), px(cy - ry)),
    );
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

fn paint_gizmo_handle(window: &mut Window, centre: (f32, f32), handle_size: f32, tint: u32) {
    let glow = (handle_size * 1.9).max(handle_size + 6.0);
    window.paint_quad(quad(
        Bounds {
            origin: point(px(centre.0 - glow * 0.5), px(centre.1 - glow * 0.5)),
            size: size(px(glow), px(glow)),
        },
        px(glow * 0.5),
        with_alpha(tint, 0x22),
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));
    window.paint_quad(quad(
        Bounds {
            origin: point(
                px(centre.0 - handle_size * 0.5),
                px(centre.1 - handle_size * 0.5),
            ),
            size: size(px(handle_size), px(handle_size)),
        },
        px((handle_size * 0.3).clamp(2.0, 5.0)),
        with_alpha(BG_STAGE, 0xf2),
        px(1.4),
        with_alpha(tint, 0xf5),
        Default::default(),
    ));
    let dot = (handle_size * 0.34).clamp(2.2, 5.0);
    window.paint_quad(quad(
        Bounds {
            origin: point(px(centre.0 - dot * 0.5), px(centre.1 - dot * 0.5)),
            size: size(px(dot), px(dot)),
        },
        px(dot * 0.5),
        with_alpha(tint, 0xff),
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));
}

fn paint_gizmo_centre_dot(window: &mut Window, centre: (f32, f32), tint: u32) {
    window.paint_quad(quad(
        Bounds {
            origin: point(px(centre.0 - 6.0), px(centre.1 - 6.0)),
            size: size(px(12.), px(12.)),
        },
        px(6.),
        with_alpha(tint, 0x20),
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));
    window.paint_quad(quad(
        Bounds {
            origin: point(px(centre.0 - 3.5), px(centre.1 - 3.5)),
            size: size(px(7.), px(7.)),
        },
        px(3.5),
        with_alpha(BG_STAGE, 0xe8),
        px(1.1),
        with_alpha(tint, 0xdd),
        Default::default(),
    ));
    window.paint_quad(quad(
        Bounds {
            origin: point(px(centre.0 - 1.6), px(centre.1 - 1.6)),
            size: size(px(3.2), px(3.2)),
        },
        px(1.6),
        with_alpha(tint, 0xff),
        px(0.),
        rgba(0x00000000),
        Default::default(),
    ));
}

/// What the shared colour picker edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorTarget {
    Chroma(ClipId),
    Background,
}

/// Live state for the shared colour picker.
#[derive(Debug, Clone)]
struct ColorPicker {
    target: ColorTarget,
    hue: f32,
    sat: f32,
    val: f32,
    alpha: f32,
    original: [u8; 3],
    original_alpha: u8,
    default_before: ([u8; 3], u8),
    was_enabled: bool,
    undo_pushed: bool,
}

/// Widget sizes the user resized, remembered between sessions.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct UiLayout {
    #[serde(default)]
    timeline_height: Option<f32>,
    #[serde(default)]
    meter_width: Option<f32>,
    #[serde(default)]
    snap_enabled: Option<bool>,
    #[serde(default)]
    gizmo_snap: Option<bool>,
    #[serde(default)]
    background: Option<[u8; 3]>,
    #[serde(default)]
    background_alpha: Option<u8>,
    /// The first-run integration prompt has been shown and dismissed.
    #[serde(default)]
    integration_prompted: bool,
}

impl UiLayout {
    fn snapping(&self) -> bool {
        // Snapping is opt-out: old layouts and fresh installs both default on.
        self.snap_enabled.unwrap_or(true)
    }

    fn gizmo_snapping(&self) -> bool {
        self.gizmo_snap.unwrap_or(true)
    }

    fn path() -> PathBuf {
        crate::dirs::cache_dir().join("layout.json")
    }

    fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
    }
}

const RECENT_LIMIT: usize = 10;
const RECENT_THUMB_W: u32 = 160;
const RECENT_THUMB_H: u32 = 90;

/// A project shown under File → Open Recent.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct RecentProject {
    path: PathBuf,
    #[serde(default)]
    name: String,
    #[serde(default)]
    thumb: Option<PathBuf>,
}

struct MessageBox {
    title: String,
    body: String,
}

fn recents_store_path() -> PathBuf {
    crate::dirs::config_dir().join("recent-projects.json")
}

fn load_recent_projects() -> Vec<RecentProject> {
    let mut list: Vec<RecentProject> = std::fs::read_to_string(recents_store_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for entry in &mut list {
        if entry.name.is_empty() {
            entry.name = entry
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.path.display().to_string());
        }
    }
    list.truncate(RECENT_LIMIT);
    list
}

fn save_recent_projects(list: &[RecentProject]) {
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(recents_store_path(), text);
    }
}

fn friendly_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text.into_owned()
    }
}

fn recent_thumb_path(project: &Path) -> PathBuf {
    let key = crate::dirs::hash_key(&project.to_string_lossy());
    crate::dirs::cache_dir()
        .join("recents")
        .join(format!("{key:016x}.bin"))
}

fn load_recent_thumb(file: &Path) -> Option<Arc<RenderImage>> {
    let bytes = std::fs::read(file).ok()?;
    if bytes.len() < 12 || &bytes[0..4] != b"QDRT" {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let data = bytes[12..].to_vec();
    if width == 0 || height == 0 || data.len() != (width as usize) * (height as usize) * 4 {
        return None;
    }
    bgra_image(width, height, data)
}

const PROJECT_THUMB_W: u32 = 320;
const PROJECT_THUMB_H: u32 = 180;

/// Render the first frame of the project into a small BMP for embedding in a
/// `.qdit` file. This runs on the save worker so the UI never stalls.
fn project_thumbnail_bmp(
    project: &Project,
    assets: &AssetCache,
    decode: Option<&[String]>,
) -> Option<Vec<u8>> {
    if project.duration() <= 0.0 {
        return None;
    }
    let (pw, ph) = project.output_size();
    if pw < 2 || ph < 2 {
        return None;
    }
    let scale = (PROJECT_THUMB_W as f32 / pw as f32)
        .min(PROJECT_THUMB_H as f32 / ph as f32)
        .min(1.0);
    let tw = ((pw as f32 * scale).round() as u32).max(2) & !1;
    let th = ((ph as f32 * scale).round() as u32).max(2) & !1;
    let mut renderer = TimelineRenderer::new(project.tracks.len(), tw, th);
    let frame = renderer.render(project, assets, 0.0, decode).ok()?;
    if frame.len() < (tw as usize) * (th as usize) * 4 {
        return None;
    }
    // The compositor produces BGRA; BMP wants RGB.
    let mut rgb = Vec::with_capacity((tw as usize) * (th as usize) * 3);
    for pixel in frame.chunks_exact(4) {
        rgb.push(pixel[2]);
        rgb.push(pixel[1]);
        rgb.push(pixel[0]);
    }
    draw_film_reel_overlay(&mut rgb, tw, th);
    let mut bmp = Vec::new();
    image::codecs::bmp::BmpEncoder::new(&mut bmp)
        .encode(&rgb, tw, th, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(bmp)
}

fn blend_thumbnail_pixel(rgb: &mut [u8], width: u32, x: i32, y: i32, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= width as i32 {
        return;
    }
    let index = ((y as u32 * width + x as u32) * 3) as usize;
    if index + 2 >= rgb.len() {
        return;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    for channel in 0..3 {
        let current = rgb[index + channel] as f32;
        rgb[index + channel] = (current + (color[channel] as f32 - current) * alpha).round() as u8;
    }
}

fn rounded_rect_contains(
    px: f32,
    py: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
) -> bool {
    if px < x0 || py < y0 || px > x1 || py > y1 {
        return false;
    }
    let nearest_x = px.clamp(x0 + radius, x1 - radius);
    let nearest_y = py.clamp(y0 + radius, y1 - radius);
    let dx = px - nearest_x;
    let dy = py - nearest_y;
    dx * dx + dy * dy <= radius * radius
}

/// Small decorative film sprocket rails around the embedded project thumbnail.
/// The image stays readable in the middle; the rails are translucent enough to
/// read as a frame rather than a heavy border.
fn draw_film_reel_overlay(rgb: &mut [u8], width: u32, height: u32) {
    if width < 48 || height < 32 {
        return;
    }
    let rail = ((width as f32 * 0.07).round() as u32).clamp(8, (width / 4).max(8)) as i32;
    let dark = [9, 11, 14];
    for y in 0..height as i32 {
        for x in 0..rail {
            let outer = x == 0 || x == rail - 1;
            let inner = x == rail - 2;
            let alpha = if outer {
                0.88
            } else if inner {
                0.58
            } else {
                0.76
            };
            blend_thumbnail_pixel(rgb, width, x, y, dark, alpha);
            blend_thumbnail_pixel(rgb, width, width as i32 - 1 - x, y, dark, alpha);
        }
        // A thin inner highlight separates the rail from the picture.
        blend_thumbnail_pixel(rgb, width, rail, y, [92, 104, 116], 0.55);
        blend_thumbnail_pixel(rgb, width, width as i32 - rail - 1, y, [92, 104, 116], 0.55);
    }

    let holes = (height / 28).clamp(4, 10) as i32;
    let hole_slot = height as f32 / holes as f32;
    let hole_h = (hole_slot * 0.48).min(rail as f32 * 1.15).max(3.0);
    let hole_w = (rail as f32 * 0.46).max(3.0);
    let radius = (hole_w * 0.5).min(hole_h * 0.35);
    let left_x = rail as f32 * 0.5;
    let right_x = width as f32 - rail as f32 * 0.5;
    for index in 0..holes {
        let cy = (index as f32 + 0.5) * hole_slot;
        for (cx, color) in [(left_x, [216, 220, 224]), (right_x, [216, 220, 224])] {
            let x0 = cx - hole_w * 0.5;
            let y0 = cy - hole_h * 0.5;
            let x1 = cx + hole_w * 0.5;
            let y1 = cy + hole_h * 0.5;
            let pad = 1.0;
            for py in (y0 - pad).floor() as i32..=(y1 + pad).ceil() as i32 {
                for px in (x0 - pad).floor() as i32..=(x1 + pad).ceil() as i32 {
                    if rounded_rect_contains(
                        px as f32 + 0.5,
                        py as f32 + 0.5,
                        x0 - pad,
                        y0 - pad,
                        x1 + pad,
                        y1 + pad,
                        radius + pad,
                    ) {
                        blend_thumbnail_pixel(rgb, width, px, py, [4, 5, 7], 0.55);
                    }
                    if rounded_rect_contains(
                        px as f32 + 0.5,
                        py as f32 + 0.5,
                        x0,
                        y0,
                        x1,
                        y1,
                        radius,
                    ) {
                        blend_thumbnail_pixel(rgb, width, px, py, color, 0.92);
                    }
                }
            }
        }
    }
}

fn store_recent_thumb_file(file: &Path, thumb: &crate::media::ImageBuf) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let mut bytes = Vec::with_capacity(12 + thumb.bgra.len());
    bytes.extend_from_slice(b"QDRT");
    bytes.extend_from_slice(&thumb.width.to_le_bytes());
    bytes.extend_from_slice(&thumb.height.to_le_bytes());
    bytes.extend_from_slice(&thumb.bgra);
    std::fs::write(file, bytes).is_ok()
}

fn keybind_store_path() -> PathBuf {
    crate::dirs::config_dir().join("keybinds.json")
}

fn load_keybinds() -> Vec<(BindAction, String)> {
    let overrides: HashMap<String, String> = std::fs::read_to_string(keybind_store_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    BindAction::ALL
        .iter()
        .copied()
        .map(|action| {
            let combo = overrides
                .get(action.id())
                .cloned()
                .unwrap_or_else(|| action.default_combo().to_string());
            (action, combo)
        })
        .collect()
}

fn save_keybinds(keybinds: &[(BindAction, String)]) {
    let map: HashMap<&str, &str> = keybinds
        .iter()
        .map(|(action, combo)| (action.id(), combo.as_str()))
        .collect();
    if let Ok(text) = serde_json::to_string_pretty(&map) {
        let _ = std::fs::write(keybind_store_path(), text);
    }
}

/// Turn the current keystroke into a GPUI combo string, e.g. `ctrl-shift-z`.
fn combo_from_keystroke(event: &KeyDownEvent) -> Option<String> {
    let stroke = &event.keystroke;
    let key = stroke.key.trim();
    if key.is_empty()
        || matches!(
            key,
            "control" | "ctrl" | "shift" | "alt" | "super" | "cmd" | "win" | "fn"
        )
    {
        return None;
    }
    let mut combo = String::new();
    if stroke.modifiers.control {
        combo.push_str("ctrl-");
    }
    if stroke.modifiers.alt {
        combo.push_str("alt-");
    }
    if stroke.modifiers.shift {
        combo.push_str("shift-");
    }
    if stroke.modifiers.platform {
        combo.push_str("cmd-");
    }
    combo.push_str(&key.to_ascii_lowercase());
    Some(combo)
}

/// Compact frame-rate formatting for the fps control.
fn fps_text(fps: f32) -> String {
    if (fps - fps.round()).abs() < 0.0005 {
        format!("{:.0}", fps)
    } else {
        let text = format!("{fps:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// "What this file is" label for the inspector: container extension, frame
/// size and bitrate, each included only when it applies to the file.
fn asset_detail_label(path: &std::path::Path, resolution: (u32, u32), bitrate: u64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ext) = path.extension() {
        let ext = ext.to_string_lossy().to_ascii_uppercase();
        if !ext.is_empty() {
            parts.push(ext);
        }
    }
    let (width, height) = resolution;
    if width >= 16 && height >= 16 {
        parts.push(format!("{width}×{height}"));
    }
    let rate = format_bitrate(bitrate);
    if !rate.is_empty() {
        parts.push(rate);
    }
    parts.join(" · ")
}

/// Compact bitrate for the inspector, e.g. `12.4 Mb/s`. Empty when unknown.
/// Scroll position that brings `playhead` into the visible span, or `None`
/// when it is already comfortably inside it.
///
/// Jumps land near the edge they came from, matching how playback pages the
/// timeline, so the surrounding clips stay readable.
fn reveal_scroll_target(playhead: f32, scroll: f32, visible: f32) -> Option<f32> {
    if visible <= 0.0 {
        return None;
    }
    let margin = (visible * 0.08).clamp(0.05, 1.5);
    if playhead < scroll + margin {
        Some((playhead - visible * 0.15).max(0.0))
    } else if playhead > scroll + visible - margin {
        Some((playhead - visible * 0.85).max(0.0))
    } else {
        None
    }
}

fn format_bitrate(bits_per_second: u64) -> String {
    if bits_per_second == 0 {
        return String::new();
    }
    let mbps = bits_per_second as f64 / 1_000_000.0;
    if mbps >= 10.0 {
        format!("{mbps:.0} Mb/s")
    } else if mbps >= 1.0 {
        format!("{mbps:.1} Mb/s")
    } else {
        format!("{:.0} kb/s", bits_per_second as f64 / 1_000.0)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Media kind guessed from a file name, used while a drag is still in flight
/// (the probe only runs once the drop happens).
fn guess_media_kind(path: &std::path::Path) -> MediaKind {
    if path_has_audio_extension(path) {
        MediaKind::Audio
    } else if crate::media::is_image_path(path) {
        MediaKind::Image
    } else {
        MediaKind::Video
    }
}

/// Track kind that can hold media of `kind`.
fn track_kind_for(kind: MediaKind) -> TrackKind {
    if kind == MediaKind::Audio {
        TrackKind::Audio
    } else {
        TrackKind::Video
    }
}

fn path_has_audio_extension(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension() else {
        return false;
    };
    matches!(
        ext.to_string_lossy().to_ascii_lowercase().as_str(),
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "opus" | "wma" | "aiff" | "aif"
    )
}

/// Read the master clock out of one status line of the audio player.
///
/// The report looks like `   1.23 M-A:  0.000 fd=  0 aq=  210KB vq=    0KB` and
/// is redrawn in place, so callers split on `\r` as well as `\n`. Lines without
/// the audio queue figure are log output, not a status report.
fn parse_playback_position(line: &[u8]) -> Option<f64> {
    let text = std::str::from_utf8(line).ok()?;
    if !text.contains("aq=") {
        return None;
    }
    // Redirected output can be prefixed with a terminal erase sequence, so take
    // the first token that reads as a position instead of only the first one.
    text.split_whitespace().take(2).find_map(|token| {
        let token = token.trim_matches(|c: char| c.is_control() || c == '[');
        token.parse::<f64>().ok().filter(|value| value.is_finite())
    })
}

/// Desaturate a BGRA frame while its source is still being processed.
fn desaturate_bgra(data: &mut [u8]) {
    data.par_chunks_exact_mut(4).for_each(|pixel| {
        let b = pixel[0] as f32;
        let g = pixel[1] as f32;
        let r = pixel[2] as f32;
        let luma = 0.0722 * b + 0.7152 * g + 0.2126 * r;
        // Keep a hint of the original tint so the frame reads as processing
        // rather than a broken layer.
        pixel[0] = (luma * 0.82 + b * 0.18) as u8;
        pixel[1] = (luma * 0.82 + g * 0.18) as u8;
        pixel[2] = (luma * 0.82 + r * 0.18) as u8;
    });
}

fn bgra_image(width: u32, height: u32, data: Vec<u8>) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 {
        return None;
    }
    let buffer = image::ImageBuffer::from_raw(width, height, data)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Longest edge of the mica-style viewport backdrop.
///
/// The backdrop is stretched over the whole viewport behind the frame, so all
/// that matters is the colour gradient, never detail. 128 pixels keep every
/// edge a smooth ramp (blockiness comes from aliased sampling, not from a low
/// pixel count) while costing a third of what a 192-pixel backdrop does.
const BACKDROP_MAX: u32 = 128;

thread_local! {
    /// Reused blur scratch. The backdrop is rebuilt for every presented preview
    /// frame, so a fresh scratch allocation per frame is pure overhead.
    static BACKDROP_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Build a small, heavily blurred copy of a rendered frame for the mica-style
/// viewport backdrop.
///
/// Each output texel averages a 3x3 grid inside its source cell (so thin
/// highlights are not lost) and the result is blurred twice, which turns the
/// downscale into a smooth gradient rather than a mosaic.
fn backdrop_blur(width: u32, height: u32, bgra: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if width < 4 || height < 4 {
        return None;
    }
    let stride = width as usize * 4;
    if bgra.len() < stride * height as usize {
        return None;
    }
    let scale = (BACKDROP_MAX as f32 / width.max(height) as f32).min(1.0);
    let sw = ((width as f32 * scale).round() as u32).clamp(16, BACKDROP_MAX);
    let sh = ((height as f32 * scale).round() as u32).clamp(16, BACKDROP_MAX);
    let mut small = vec![0u8; sw as usize * sh as usize * 4];
    // The scratch is lent out for the duration of the work and handed back
    // afterwards, so the next frame does not allocate.
    let mut tmp = BACKDROP_SCRATCH.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    // Independent output rows: this runs for every presented preview frame, so
    // the downscale is spread over the pool instead of blocking one thread.
    small
        .par_chunks_mut(sw as usize * 4)
        .enumerate()
        .for_each(|(sy, out_row)| {
            let sy = sy as u32;
            let y0 = (sy as u64 * height as u64 / sh as u64) as usize;
            let y1 = (((sy as u64 + 1) * height as u64 / sh as u64) as usize)
                .max(y0 + 1)
                .min(height as usize);
            for sx in 0..sw {
                let x0 = (sx as u64 * width as u64 / sw as u64) as usize;
                let x1 = (((sx as u64 + 1) * width as u64 / sw as u64) as usize)
                    .max(x0 + 1)
                    .min(width as usize);
                let (mut b, mut g, mut r, mut n) = (0u32, 0u32, 0u32, 0u32);
                for ky in 0..3 {
                    let y = y0 + (y1 - y0) * ky / 3;
                    let row = &bgra[y * stride..(y + 1) * stride];
                    for kx in 0..3 {
                        let x = x0 + (x1 - x0) * kx / 3;
                        let i = x * 4;
                        b += row[i] as u32;
                        g += row[i + 1] as u32;
                        r += row[i + 2] as u32;
                        n += 1;
                    }
                }
                let o = sx as usize * 4;
                out_row[o] = (b / n) as u8;
                out_row[o + 1] = (g / n) as u8;
                out_row[o + 2] = (r / n) as u8;
                out_row[o + 3] = 255;
            }
        });
    tmp.clear();
    tmp.resize(small.len(), 0);
    for _ in 0..2 {
        box_blur_h(&small, &mut tmp, sw, sh);
        box_blur_v(&tmp, &mut small, sw, sh);
    }
    BACKDROP_SCRATCH.with(|cell| *cell.borrow_mut() = tmp);
    Some((sw, sh, small))
}

fn box_blur_h(src: &[u8], dst: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    // Output rows only read from `src`, so they are independent.
    dst.par_chunks_mut(w * 4)
        .take(h)
        .enumerate()
        .for_each(|(y, out_row)| {
            let row_start = y * w * 4;
            for x in 0..w {
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(w - 1);
                let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                for xx in x0..=x1 {
                    let i = row_start + xx * 4;
                    b += src[i] as u32;
                    g += src[i + 1] as u32;
                    r += src[i + 2] as u32;
                }
                let n = (x1 - x0 + 1) as u32;
                let o = x * 4;
                out_row[o] = (b / n) as u8;
                out_row[o + 1] = (g / n) as u8;
                out_row[o + 2] = (r / n) as u8;
                out_row[o + 3] = 255;
            }
        });
}

fn box_blur_v(src: &[u8], dst: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    dst.par_chunks_mut(w * 4)
        .take(h)
        .enumerate()
        .for_each(|(y, out_row)| {
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(h - 1);
            let n = (y1 - y0 + 1) as u32;
            for x in 0..w {
                let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                for yy in y0..=y1 {
                    let i = (yy * w + x) * 4;
                    b += src[i] as u32;
                    g += src[i + 1] as u32;
                    r += src[i + 2] as u32;
                }
                let o = x * 4;
                out_row[o] = (b / n) as u8;
                out_row[o + 1] = (g / n) as u8;
                out_row[o + 2] = (r / n) as u8;
                out_row[o + 3] = 255;
            }
        });
}

fn decode_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    let mut data = img.into_raw();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    bgra_image(w, h, data)
}

fn decode_icon() -> Option<Arc<RenderImage>> {
    decode_image(ICON_ART)
}

fn debug_log(line: &str) {
    use std::io::Write as _;
    if std::env::var_os("QDIT_DEBUG").is_none() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::dirs::cache_dir().join("debug.log"))
    {
        let _ = writeln!(file, "{:?} {line}", std::time::SystemTime::now());
    }
}

fn preview_dims(project: &Project) -> (u32, u32) {
    let max_w = 1280.0f32;
    let max_h = 720.0f32;
    let (width, height) = project.output_size();
    let scale = (max_w / width.max(1) as f32)
        .min(max_h / height.max(1) as f32)
        .min(1.0);
    let w = ((width as f32 * scale) as u32) & !1;
    let h = ((height as f32 * scale) as u32) & !1;
    (w.max(2), h.max(2))
}

impl Editor {
    pub fn new(cx: &mut Context<Self>, initial_files: Vec<PathBuf>) -> Self {
        let layout = UiLayout::load();
        let keybinds = load_keybinds();
        let recents = load_recent_projects();
        let mut recent_thumbs = HashMap::new();
        for entry in &recents {
            if recent_thumbs.contains_key(&entry.path) {
                continue;
            }
            if let Some(file) = &entry.thumb
                && let Some(image) = load_recent_thumb(file)
            {
                recent_thumbs.insert(entry.path.clone(), image);
            }
        }
        // Re-apply the user's combos on every launch so the keybinds menu is
        // always the source of truth.
        cx.clear_key_bindings();
        cx.bind_keys(
            keybinds
                .iter()
                .filter(|(_, combo)| !combo.trim().is_empty())
                .map(|(action, combo)| action.binding(combo))
                .collect::<Vec<_>>(),
        );
        let focus = cx.focus_handle();
        let mut project = Project::new("Untitled");
        if let Some(background) = layout.background {
            project.background = background;
        }
        if let Some(alpha) = layout.background_alpha {
            project.background_alpha = alpha;
        }
        let preview_size = preview_dims(&project);
        let default_background = project.background;
        let default_background_alpha = project.background_alpha;
        let (ui_tx, ui_rx) = unbounded();
        let assets = Arc::new(AssetCache::new());
        let preview_worker = PreviewWorker::new(assets.clone());

        // Kick off capability probing / cache load immediately, off the UI thread.
        {
            let tx = ui_tx.clone();
            std::thread::spawn(move || {
                let (hw, cached) = HwInfo::load_fast();
                let hw = Arc::new(hw);
                let _ = tx.send(UiMsg::HwReady(hw, cached));
            });
        }

        // System RAM telemetry: sampled on a worker every 5 s instead of per frame.
        {
            let tx = ui_tx.clone();
            std::thread::spawn(move || {
                let mut system = sysinfo::System::new();
                let pid = sysinfo::get_current_pid().ok();
                loop {
                    system.refresh_memory();
                    let used = system.used_memory() / (1024 * 1024);
                    let total = system.total_memory() / (1024 * 1024);
                    let mut own = 0u64;
                    if let Some(pid) = pid {
                        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]));
                        own = system
                            .process(pid)
                            .map(|process| process.memory() / (1024 * 1024))
                            .unwrap_or(0);
                    }
                    if tx.send(UiMsg::Ram(used, total, own)).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
        }

        let poll_task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let alive = weak
                    .update(cx, |this, cx| {
                        this.poll(cx);
                        this.release_retired_images(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        // Playback gets its own lightweight pump. Re-running the full poll at
        // frame rate would repaint meters and status surfaces at 100+ Hz and
        // starve the decoder; this task only presents decoded frames.
        let playback_task = cx.spawn(async move |weak, cx| {
            loop {
                let playing = match weak.update(cx, |this, cx| {
                    if this.drain_playback() {
                        cx.notify();
                    }
                    this.release_retired_images(cx);
                    this.playing
                }) {
                    Ok(playing) => playing,
                    Err(_) => break,
                };
                let delay = if playing {
                    Duration::from_millis(4)
                } else {
                    Duration::from_millis(16)
                };
                cx.background_executor().timer(delay).await;
            }
        });

        Self {
            focus,
            project,
            assets,
            thumbs: HashMap::new(),
            filmstrips: HashMap::new(),
            logo: decode_icon(),
            splash_art: decode_image(SPLASH_ART),
            hw: None,
            hw_badge: "detecting hardware...".to_string(),
            splash: true,
            splash_started: Instant::now(),
            splash_status: "Warming up the media engine".to_string(),
            status: "Ready".to_string(),
            error: None,
            playhead: 0.0,
            playing: false,
            pending_play: false,
            play_stop: None,
            play_rx: None,
            selection: Vec::new(),
            pps: 90.0,
            scroll: 0.0,
            fps_edit: None,
            drag: None,
            drag_undo: false,
            snap_enabled: layout.snapping(),
            marquee: None,
            context_menu: None,
            gizmo_drag: None,
            gizmo_undo: false,
            gizmo_changed: false,
            gizmo_geom: Rc::new(RefCell::new(Bounds::default())),
            blur_draw_mode: false,
            blur_drag: None,
            blur_undo: false,
            drop_preview: None,
            name_hover: None,
            name_overlay: None,
            show_preview: true,
            show_timeline: true,
            timeline_height: layout
                .timeline_height
                .map(|value| value.clamp(220.0, 2000.0))
                .unwrap_or(360.0),
            splitter_drag: false,
            detached_panel: None,
            detached_window: None,
            render_window_id: None,
            open_menu: None,
            open_submenu: None,
            color_picker: None,
            color_eyedropper: false,
            color_drag: None,
            color_slider_bounds: Rc::new(RefCell::new([Bounds::default(); 4])),
            picker_hover_pos: None,
            picker_hover_color: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            key_tool: false,
            selected_keys: Vec::new(),
            key_clipboard: Vec::new(),
            key_menu: None,
            key_drag: None,
            key_sync_master: None,
            key_sync_mode: KeySyncMode::Relative,
            motion_draw_mode: false,
            motion_drag: None,
            motion_tracking: HashMap::new(),
            motion_token: 1,
            stick_target: None,
            stick_point: None,
            stick_pick: false,
            show_keybinds: false,
            keybind_capture: None,
            keybinds,
            keybind_scroll: ScrollHandle::new(),
            recents,
            recent_thumbs,
            pending_recent_thumb: None,
            message_box: None,
            pending_assets: HashSet::new(),
            missing_assets: HashSet::new(),
            loading_total: 0,
            loading_done: 0,
            resume_after_loading: false,
            spinner_phase: 0,
            last_spin: Instant::now(),
            preview: None,
            preview_blur: None,
            retired_images: Vec::new(),
            cache_hover_label: false,
            cache_hover_panel: false,
            cache_details_scroll: ScrollHandle::new(),
            cache_footprints: Vec::new(),
            preview_dest: Rc::new(RefCell::new(Bounds::default())),
            preview_bounds: Rc::new(RefCell::new(Bounds::default())),
            preview_size,
            preview_worker,
            preview_applied: 0,
            preview_reset: true,
            last_preview_key: None,
            preview_shown: None,
            geometry: Rc::new(RefCell::new(Geometry::default())),
            ui_tx,
            ui_rx,
            export_ui: ExportUi::default(),
            show_export: false,
            show_settings: false,
            show_props: false,
            props_edit: None,
            show_integration: !layout.integration_prompted,
            integration_file_assoc: true,
            integration_thumbnail: true,
            integration_prompted: layout.integration_prompted,
            integration_message: None,
            project_viewer: None,
            settings_size_edit: None,
            settings_crop_edit: None,
            settings_asset_dropdown: false,
            settings_asset_anchor: Rc::new(RefCell::new(None)),
            export_run: None,
            project_path: None,
            revision: 1,
            audio_child: None,
            audio_cache: None,
            audio_levels: None,
            meter_db: [-60.0; 4],
            meter_width: layout
                .meter_width
                .map(|value| value.clamp(96.0, 360.0))
                .unwrap_or(132.0),
            default_background,
            default_background_alpha,
            meter_height: Rc::new(RefCell::new(0.0)),
            meter_drag: None,
            audio_mixing: false,
            audio_mix_due: None,
            preview_zoom: 1.0,
            preview_pan: (0.0, 0.0),
            preview_pan_drag: None,
            gizmo_snap: layout.gizmo_snapping(),
            vscroll: 0.0,
            vscroll_drag: None,
            hscroll_drag: None,
            inspector_scroll: ScrollHandle::new(),
            inspector_drag: None,
            timeline_pan: None,
            inspector_tab: InspectorTab::Properties,
            inspector_dropdown: None,
            blend_anchor: Rc::new(RefCell::new(None)),
            ease_anchor: Rc::new(RefCell::new(None)),
            motion_ease_anchor: Rc::new(RefCell::new(None)),
            blur_type_anchor: Rc::new(RefCell::new(None)),
            blur_kernel_anchor: Rc::new(RefCell::new(None)),
            blur_panel_type_anchor: Rc::new(RefCell::new(None)),
            blur_panel_kernel_anchor: Rc::new(RefCell::new(None)),
            ram_mb: None,
            initial_files,
            restore_done: false,
            startup_ready: false,
            _poll_task: poll_task,
            _playback_task: playback_task,
        }
    }

    // ---------------------------------------------------------------- polling

    fn poll(&mut self, cx: &mut Context<Self>) {
        let mut dirty = false;
        while let Ok(msg) = self.ui_rx.try_recv() {
            dirty = true;
            match msg {
                UiMsg::HwReady(hw, _cached) => {
                    self.hw_badge = Self::compute_badge(&hw);
                    self.hw = Some(hw.clone());
                    self.splash_status = "Loading workspace".to_string();
                    self.startup_ready = true;
                    // Validate hardware encoders in the background and persist.
                    let tx = self.ui_tx.clone();
                    std::thread::spawn(move || {
                        hw.verify_common_encoders();
                        // Unpack the embedded audio player ahead of first use.
                        let _ = ff::ffplay();
                        let _ = tx.send(UiMsg::HwVerified);
                    });
                }
                UiMsg::HwVerified => {
                    if let Some(hw) = &self.hw {
                        self.hw_badge = Self::compute_badge(hw);
                    }
                    self.sync_thumbs();
                }
                UiMsg::AssetReady(path, asset, append, target) => {
                    self.missing_assets.remove(&path);
                    self.sync_thumb_for(&path, &asset);
                    // A saved project may predate animated images decoding as
                    // video; correct its clips as soon as the file is probed.
                    if self.project.refresh_clip_media(&asset.media) {
                        self.last_preview_key = None;
                        self.mark_dirty(cx, false);
                    }
                    if asset.media.has_usable_audio() && self.playing {
                        // Audio is still being decoded for the waveform and
                        // mix; pause and continue as soon as it is ready.
                        self.stop_playback();
                        self.resume_after_loading = true;
                        self.status = format!(
                            "Paused while {} is processed",
                            asset
                                .media
                                .path
                                .file_name()
                                .map(|name| name.to_string_lossy())
                                .unwrap_or_default()
                        );
                    }
                    if append {
                        let was_empty = self.project.tracks.iter().all(|t| t.clips.is_empty());
                        let mut adopted: Option<f32> = None;
                        if was_empty
                            && asset.media.kind == MediaKind::Video
                            && asset.media.fps > 1.0
                        {
                            adopted = Some((asset.media.fps * 1000.0).round() / 1000.0);
                        }
                        let mut placed = false;
                        if let Some((track_id, time)) = target {
                            placed = self
                                .project
                                .add_asset_on_track(track_id, &asset.media, time)
                                .is_some();
                        }
                        if !placed {
                            let at = self.playhead;
                            self.project.add_asset(&asset.media, Some(at));
                        }
                        if let Some(fps) = adopted {
                            self.project.fps = fps.clamp(1.0, 240.0);
                            self.preview_reset = true;
                            self.status = format!("Project set to {fps:.3} fps");
                        }
                        self.mark_dirty(cx, false);
                    } else {
                        self.last_preview_key = None;
                        self.request_preview(false);
                        // The clip that referenced this media may have been
                        // removed while it was being probed.
                        if !self
                            .project
                            .media_paths()
                            .iter()
                            .any(|media| media == &path)
                        {
                            self.release_media_path(&path);
                        }
                    }
                }
                UiMsg::AssetCached(path) => {
                    self.missing_assets.remove(&path);
                    if self.pending_assets.remove(&path) {
                        self.loading_done = self
                            .loading_done
                            .saturating_add(1)
                            .min(self.loading_total.max(1));
                    }
                    if self
                        .project
                        .media_paths()
                        .iter()
                        .any(|media| media == &path)
                    {
                        if let Some(asset) = self.assets.get(&path) {
                            self.sync_thumb_for(&path, &asset);
                        }
                    } else {
                        // Cached after its last clip disappeared: do not keep
                        // the decoded asset or its draw-ready images alive.
                        self.release_media_path(&path);
                    }
                    // The desaturation overlay depends on the pending set, not
                    // the project revision, so bypass the request de-dup key.
                    self.last_preview_key = None;
                    self.request_preview(false);
                    if self.pending_assets.is_empty() {
                        self.request_audio_mix();
                        self.status = "Assets ready".to_string();
                    }
                    self.try_resume_after_loading();
                    cx.notify();
                }
                UiMsg::MotionReady(clip_id, tracked_path, token, result) => {
                    if self.motion_tracking.get(&clip_id).copied() != Some(token) {
                        // A newer tracking job owns this clip now.
                        cx.notify();
                        continue;
                    }
                    self.motion_tracking.remove(&clip_id);
                    // The clip may have been retargeted or restored from undo
                    // while the tracker was running; its samples belong to the
                    // source that was tracked, not whatever is there now.
                    if !self
                        .project
                        .clip(clip_id)
                        .is_some_and(|(_, clip)| clip.path == tracked_path)
                    {
                        cx.notify();
                        continue;
                    }
                    match result {
                        Ok(mut track) => {
                            // A re-track keeps the curve the user chose; the
                            // tracker itself always emits linear samples.
                            track.ease = self
                                .project
                                .clip(clip_id)
                                .and_then(|(_, clip)| clip.motion.as_ref())
                                .map(|motion| motion.ease)
                                .unwrap_or_default();
                            let samples = track.samples.len();
                            let span = track.last_time();
                            self.project.set_motion_track(clip_id, Some(track));
                            self.status =
                                format!("Motion tracked: {samples} samples over {span:.1}s");
                            self.mark_dirty(cx, true);
                        }
                        Err(err) => {
                            self.error = Some(format!("Motion tracking failed: {err}"));
                            self.status = "Motion tracking failed".to_string();
                            cx.notify();
                        }
                    }
                }
                UiMsg::AssetFailed(path, err) => {
                    self.missing_assets.insert(path.clone());
                    if self.pending_assets.remove(&path) {
                        self.loading_done = self
                            .loading_done
                            .saturating_add(1)
                            .min(self.loading_total.max(1));
                    }
                    self.error = Some(format!("{}: {err}", path.display()));
                    self.last_preview_key = None;
                    self.request_preview(false);
                    self.try_resume_after_loading();
                    cx.notify();
                }
                UiMsg::ReplacePicked(clip_id, path) => {
                    if let Some(path) = path {
                        self.begin_media_replacement(clip_id, path);
                    }
                }
                UiMsg::ReplaceReady(clip_id, old_path, asset) => {
                    self.finish_media_replacement(clip_id, old_path, asset, cx);
                }
                UiMsg::ReplaceFailed(path, err) => {
                    self.error = Some(format!("Could not replace with {}: {err}", path.display()));
                    self.status = "Media replacement failed".to_string();
                    cx.notify();
                }
                UiMsg::InspectPicked(Some(path)) => {
                    self.status = format!("Reading {}", friendly_path(&path));
                    let tx = self.ui_tx.clone();
                    std::thread::spawn(move || {
                        let loaded =
                            Project::load_with_thumbnail(&path).map_err(|err| format!("{err:#}"));
                        let _ = tx.send(UiMsg::InspectReady(path, loaded));
                    });
                }
                UiMsg::InspectPicked(None) => {}
                UiMsg::InspectReady(path, loaded) => match loaded {
                    Ok((project, thumbnail)) => {
                        let thumbnail_bytes = thumbnail.as_ref().map(Vec::len).unwrap_or(0);
                        let image = thumbnail.as_deref().and_then(decode_image);
                        self.project_viewer = Some(ProjectViewer {
                            path,
                            project,
                            thumbnail: image,
                            thumbnail_bytes,
                        });
                        self.error = None;
                        self.status = "Project viewer".to_string();
                    }
                    Err(err) => {
                        self.error = Some(format!("Could not inspect {}: {err}", path.display()));
                        self.status = "Project viewer failed".to_string();
                    }
                },
                UiMsg::ImportPicked(paths) => {
                    if !paths.is_empty() {
                        self.spawn_asset_load(paths, true, None);
                    }
                }
                UiMsg::ExportPicked(Some(path)) => {
                    self.start_export(path, cx);
                }
                UiMsg::ExportPicked(None) => {}
                UiMsg::ProjectPicked(Some(path)) => {
                    self.open_project(path, cx);
                }
                UiMsg::ProjectPicked(None) => {}
                UiMsg::ProjectSavePicked(Some(path)) => {
                    self.save_project_to(path);
                }
                UiMsg::ProjectSavePicked(None) => {}
                UiMsg::ProjectSaved(path, err) => {
                    if err.is_empty() {
                        self.project_path = Some(path.clone());
                        self.status = format!("Saved {}", path.display());
                    } else {
                        self.error = Some(err);
                    }
                }
                UiMsg::AudioReady(key, rendered) => {
                    self.audio_mixing = false;
                    let current_key = audio::mix_key(&self.project);
                    if key == current_key {
                        match rendered {
                            Some(rendered) => {
                                if let Some((old_path, _)) =
                                    self.audio_cache.replace((rendered.path.clone(), key))
                                    && old_path != rendered.path
                                {
                                    let _ = std::fs::remove_file(old_path);
                                }
                                self.audio_levels = Some((rendered.levels, key));
                                if self.playing {
                                    // Restart both clocks together so the fresh mix
                                    // cannot start from a different position than
                                    // the picture that is already on screen.
                                    let at = self.playhead;
                                    self.stop_playback();
                                    self.playhead = at;
                                    self.start_playback();
                                }
                                self.try_resume_after_loading();
                            }
                            None => {
                                // Never leave the UI locked on a mix that could not
                                // be produced; the picture can still play silently.
                                self.resume_after_loading = false;
                                self.status = "Audio preview unavailable".to_string();
                                cx.notify();
                            }
                        }
                    } else {
                        // Stale mix for an older audio signature: drop it and
                        // catch up with the current project.
                        if let Some(rendered) = rendered {
                            let _ = std::fs::remove_file(rendered.path);
                        }
                        self.request_audio_mix();
                    }
                }
                UiMsg::PlaybackAudio {
                    clock,
                    start,
                    stop,
                    ready,
                    active,
                } => {
                    if stop.load(Ordering::Relaxed) {
                        ready.store(true, Ordering::Relaxed);
                    } else {
                        let started = self.start_audio_preview_with_clock(clock, start);
                        active.store(started, Ordering::Relaxed);
                        ready.store(true, Ordering::Relaxed);
                    }
                }
                UiMsg::Ram(used, total, own) => {
                    self.ram_mb = Some((used, total, own));
                }
                UiMsg::Export(event) => self.handle_export_event(event, cx),
            }
        }

        self.tick_audio_mix();
        self.try_resume_after_loading();

        // Long drags keep the timeline scrolling while the pointer rests near
        // an edge; drag events only arrive on movement, so the poll drives it.
        if self.tick_auto_scroll() {
            dirty = true;
        }

        // Asset name overlay: while the pointer rests on a name this is a
        // couple of comparisons per poll, and nothing at all otherwise.
        if self.name_hover.is_some() {
            // The row disappears when the clip is deleted or deselected, and a
            // removed element never reports hover-out, so drop it here.
            if self
                .name_hover
                .as_ref()
                .map(|hover| self.primary_selection() != Some(hover.clip))
                .unwrap_or(false)
            {
                self.name_hover = None;
                self.name_overlay = None;
                dirty = true;
            } else if self.name_overlay.is_none()
                && let Some(hover) = &self.name_hover
                && hover.started.elapsed() >= NAME_OVERLAY_DELAY
            {
                self.name_overlay = Some((hover.text.clone(), hover.anchor));
                dirty = true;
            }
        }

        while let Some(result) = self.preview_worker.try_recv() {
            if self.playing {
                continue;
            }
            if result.token < self.preview_applied {
                continue;
            }
            if let Some(err) = result.error {
                self.error = Some(format!("Preview render failed: {err}"));
                if self.pending_play {
                    self.pending_play = false;
                    self.status = "Could not prepare the first playback frame".to_string();
                }
                dirty = true;
                continue;
            }
            if self.pending_recent_thumb.is_some()
                && self.pending_assets.is_empty()
                && result.t.abs() < 0.05
                && let Some(path) = self.pending_recent_thumb.take()
            {
                self.store_recent_thumbnail(&path, result.width, result.height, &result.frame);
                dirty = true;
            }
            let mut frame = result.frame;
            self.desaturate_if_pending(&mut frame);
            let blur = backdrop_blur(result.width, result.height, &frame);
            if let Some(image) = bgra_image(result.width, result.height, frame) {
                debug_log(&format!(
                    "preview applied t={:.3} size={}x{} token={}",
                    result.t, result.width, result.height, result.token
                ));
                let previous = self.preview.replace(image);
                let blur = blur.and_then(|(width, height, data)| bgra_image(width, height, data));
                let previous_blur = std::mem::replace(&mut self.preview_blur, blur);
                self.retire_preview(previous, previous_blur);
                self.preview_applied = result.token;
                let fps = self.project.fps.max(1.0) as f64;
                self.preview_shown = Some((self.revision, (result.t * fps).round() as i64));
                self.error = None;
                dirty = true;

                // A play request parked while this frame was rendering can now
                // start audio and video together.
                if self.pending_play {
                    let frame_index = (self.playhead * fps).round() as i64;
                    if self.preview_shown == Some((self.revision, frame_index)) {
                        self.start_playback();
                    }
                }
            } else if self.pending_play {
                self.pending_play = false;
                self.status = "Could not prepare the first playback frame".to_string();
                dirty = true;
            }
        }

        // Audio meter: read the mixed envelope at the playhead and apply a
        // fast attack / slow release in dB.
        let mut targets = [-60.0f32; 4];
        if let Some((levels, _)) = &self.audio_levels {
            if !levels.frames.is_empty() {
                let index = ((self.playhead / levels.window_secs.max(1e-6)) as isize)
                    .clamp(0, levels.frames.len() as isize - 1)
                    as usize;
                let frame = levels.frames[index];
                let to_db = |value: f32| {
                    if value <= 1e-5 {
                        -60.0
                    } else {
                        (20.0 * value.log10()).clamp(-60.0, 0.0)
                    }
                };
                targets = [
                    to_db(frame.peak_l),
                    to_db(frame.peak_r),
                    to_db(frame.rms_l),
                    to_db(frame.rms_r),
                ];
            }
        }
        for (index, target) in targets.iter().enumerate() {
            let current = self.meter_db[index];
            let next = if *target >= current {
                *target
            } else {
                (current - 2.5).max(*target).max(-60.0)
            };
            if (next - current).abs() > 0.05 {
                dirty = true;
            }
            self.meter_db[index] = next;
        }

        if let Some(handle) = self.detached_window {
            if !cx.windows().contains(&handle) {
                let title = self
                    .detached_panel
                    .map(|panel| panel.title())
                    .unwrap_or("Panel");
                self.detached_window = None;
                self.detached_panel = None;
                self.show_preview = true;
                self.show_timeline = true;
                self.status = format!("{title} rejoined");
                dirty = true;
            }
        }

        if (!self.pending_assets.is_empty()
            || self.pending_audio()
            || !self.motion_tracking.is_empty())
            && self.last_spin.elapsed() >= Duration::from_millis(90)
        {
            self.spinner_phase = self.spinner_phase.wrapping_add(1);
            self.last_spin = Instant::now();
            dirty = true;
        }

        if self.splash {
            dirty = true;
            if self.startup_ready
                && !self.restore_done
                && self.splash_started.elapsed() >= SPLASH_MIN
            {
                self.finish_startup(cx);
            }
        }

        if dirty {
            cx.notify();
        }
    }

    /// Present the newest decoded playback frame. Called by the dedicated
    /// playback pump so full UI polling stays at its normal cadence.
    fn drain_playback(&mut self) -> bool {
        if !self.playing {
            return false;
        }
        let mut latest: Option<(Vec<u8>, f64, u32, u32)> = None;
        let mut ended = false;
        {
            let Some(rx) = &self.play_rx else {
                return false;
            };
            loop {
                match rx.try_recv() {
                    Ok((data, t, width, height)) => {
                        if data.is_empty() {
                            ended = true;
                        } else {
                            latest = Some((data, t, width, height));
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        ended = true;
                        break;
                    }
                }
            }
        }
        let mut dirty = false;
        if let Some((mut data, t, width, height)) = latest {
            self.desaturate_if_pending(&mut data);
            let blur = backdrop_blur(width, height, &data);
            let previous = match bgra_image(width, height, data) {
                Some(image) => self.preview.replace(image),
                None => None,
            };
            let blur = blur.and_then(|(width, height, data)| bgra_image(width, height, data));
            let previous_blur = std::mem::replace(&mut self.preview_blur, blur);
            self.retire_preview(previous, previous_blur);
            debug_log(&format!(
                "playback frame applied t={t:.3} size={width}x{height}"
            ));
            self.playhead = t;
            self.preview_shown = Some((
                self.revision,
                (t * self.project.fps.max(1.0) as f64).round() as i64,
            ));
            // Playback pages the timeline along with the playhead so the
            // picture never runs off the visible part of the timeline.
            self.follow_playhead();
            dirty = true;
        }
        if ended {
            self.stop_playback();
            self.status = "Playback finished".to_string();
            dirty = true;
        }
        dirty
    }

    fn compute_badge(hw: &HwInfo) -> String {
        let encoder = hw
            .cached_hardware_encoder(VideoCodec::H264)
            .unwrap_or_else(|| "software".to_string());
        // Prefer the GPU that actually matches the chosen encoder brand.
        let vendor_hint = match encoder.as_str() {
            "NVENC" => "nvidia",
            "AMF" => "radeon",
            "QSV" => "intel",
            "VideoToolbox" => "apple",
            _ => "",
        };
        let gpu = hw
            .gpus
            .iter()
            .find(|g| {
                let lower = g.to_ascii_lowercase();
                !vendor_hint.is_empty() && lower.contains(vendor_hint)
            })
            .or_else(|| hw.gpus.first())
            .cloned();
        match gpu {
            Some(gpu) => format!("{encoder} · {} decode · {gpu}", hw.decode_label()),
            None => format!("{encoder} · {} decode", hw.decode_label()),
        }
    }

    fn finish_startup(&mut self, cx: &mut Context<Self>) {
        if self.restore_done {
            return;
        }
        self.restore_done = true;
        self.splash = false;
        self.splash_status.clear();
        // The splash artwork is only needed before the editor appears; drop the
        // decoded BGRA image (~8 MB for the 1632x1232 source) afterwards.
        self.splash_art = None;

        if let Some(path) = std::env::var_os("QDIT_OPEN_PROJECT").map(PathBuf::from) {
            self.open_project(path, cx);
            return;
        }
        if !self.initial_files.is_empty() {
            let files = std::mem::take(&mut self.initial_files);
            self.spawn_asset_load(files, true, None);
        } else if cfg!(debug_assertions) && Self::load_autosave().is_some() {
            let project = Self::load_autosave().expect("checked above");
            let paths = project.media_paths();
            self.project = project;
            self.project_path = None;
            self.preview_size = preview_dims(&self.project);
            self.preview_reset = true;
            self.refresh_missing_assets();
            self.status = "Restored previous session".to_string();
            if !paths.is_empty() {
                let assets = self.assets.clone();
                let tx = self.ui_tx.clone();
                let hw_args = self.decode_args();
                self.pending_assets.extend(paths.iter().cloned());
                std::thread::spawn(move || {
                    let probed: Vec<(PathBuf, bool)> = paths
                        .par_iter()
                        .map(|path| match assets.probe_asset(path) {
                            Ok(asset) => {
                                let _ =
                                    tx.send(UiMsg::AssetReady(path.clone(), asset, false, None));
                                (path.clone(), true)
                            }
                            Err(err) => {
                                let _ =
                                    tx.send(UiMsg::AssetFailed(path.clone(), format!("{err:#}")));
                                (path.clone(), false)
                            }
                        })
                        .collect();
                    probed
                        .par_iter()
                        .filter(|(_, ok)| *ok)
                        .for_each(|(path, _)| {
                            assets.cache_art(path, hw_args.as_deref());
                            let _ = tx.send(UiMsg::AssetCached(path.clone()));
                        });
                });
            }
        }
        if let Some(hw) = &self.hw {
            self.hw_badge = Self::compute_badge(hw);
        }
        self.preview_reset = true;
        self.request_preview(false);
        cx.notify();
    }

    fn decode_args(&self) -> Option<Vec<String>> {
        self.hw.as_ref().and_then(|hw| hw.decode_args())
    }

    fn selected_visual(&self) -> Option<&crate::model::Clip> {
        let clip = self
            .primary_selection()
            .and_then(|id| self.project.clip(id))
            .map(|(_, clip)| clip)?;
        if clip.kind == MediaKind::Audio {
            None
        } else {
            Some(clip)
        }
    }

    fn gizmo_shape_for(&self, clip: &crate::model::Clip) -> Option<GizmoShape> {
        let bounds = *self.gizmo_geom.borrow();
        let elapsed = (self.playhead - clip.start).max(0.0);
        let _ = elapsed;
        let sample = self.project.transform_for(clip, self.playhead);
        compute_gizmo_shape(
            bounds,
            self.project.width,
            self.project.height,
            self.project.crop_pixels(),
            clip,
            sample,
            self.preview_zoom,
            self.preview_pan,
        )
    }

    fn gizmo_hit(&self, shape: &GizmoShape, position: (f32, f32)) -> Option<GizmoMode> {
        let dist =
            |a: (f32, f32), b: (f32, f32)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        if dist(position, shape.knob) <= 14.0 {
            return Some(GizmoMode::Rotate);
        }
        if dist(position, shape.skew_knob) <= 12.0 {
            return Some(GizmoMode::Skew);
        }
        for (index, edge) in shape.edge_mids.iter().enumerate() {
            if dist(position, *edge) <= 11.0 {
                return Some(if index < 2 {
                    GizmoMode::MorphX
                } else {
                    GizmoMode::MorphY
                });
            }
        }
        for corner in shape.corners {
            if dist(position, corner) <= 12.0 {
                return Some(GizmoMode::Scale);
            }
        }
        // Point in the morphed, sheared and rotated rectangle test.
        let (cx, cy) = shape.center;
        let theta = -shape.rotation.to_radians();
        let dx = position.0 - cx;
        let dy = position.1 - cy;
        let rotated_x = dx * theta.cos() - dy * theta.sin();
        let ly = dx * theta.sin() + dy * theta.cos();
        let lx = rotated_x - ly * shape.skew_tan;
        if lx.abs() <= shape.half.0 && ly.abs() <= shape.half.1 {
            return Some(GizmoMode::Move);
        }
        None
    }

    /// Convert a window position to normalised full-project coordinates,
    /// accounting for crop, zoom and pan.
    fn blur_project_point(&self, position: gpui::Point<Pixels>) -> Option<(f32, f32)> {
        let dest = *self.preview_dest.borrow();
        let width = f32_of(dest.size.width);
        let height = f32_of(dest.size.height);
        if width <= 1.0 || height <= 1.0 {
            return None;
        }
        let crop = self.project.crop.clamped();
        let u = (f32_of(position.x) - f32_of(dest.origin.x)) / width;
        let v = (f32_of(position.y) - f32_of(dest.origin.y)) / height;
        Some((crop.x + u * crop.w, crop.y + v * crop.h))
    }

    fn blur_screen_rect(&self, region: BlurRegion) -> Option<Bounds<Pixels>> {
        let dest = *self.preview_dest.borrow();
        let width = f32_of(dest.size.width);
        let height = f32_of(dest.size.height);
        if width <= 1.0 || height <= 1.0 {
            return None;
        }
        let crop = self.project.crop.clamped();
        let left = (region.x - crop.x) / crop.w.max(1e-6);
        let top = (region.y - crop.y) / crop.h.max(1e-6);
        Some(Bounds {
            origin: point(
                px(f32_of(dest.origin.x) + left * width),
                px(f32_of(dest.origin.y) + top * height),
            ),
            size: size(
                px(region.w / crop.w.max(1e-6) * width),
                px(region.h / crop.h.max(1e-6) * height),
            ),
        })
    }

    fn blur_rect_from_points(
        &self,
        a: (f32, f32),
        b: (f32, f32),
        template: BlurRegion,
    ) -> BlurRegion {
        let crop = self.project.crop.clamped();
        let (right, bottom) = (crop.x + crop.w, crop.y + crop.h);
        let ax = a.0.clamp(crop.x, right);
        let ay = a.1.clamp(crop.y, bottom);
        let bx = b.0.clamp(crop.x, right);
        let by = b.1.clamp(crop.y, bottom);
        BlurRegion {
            x: ax.min(bx),
            y: ay.min(by),
            w: (ax - bx).abs(),
            h: (ay - by).abs(),
            ..template
        }
        .clamped()
    }

    fn begin_blur_drag(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.stop_playback();
        let pointer = (f32_of(event.position.x), f32_of(event.position.y));
        let Some(project_point) = self.blur_project_point(event.position) else {
            return;
        };
        if self.blur_draw_mode {
            let crop = self.project.crop.clamped();
            if project_point.0 < crop.x
                || project_point.0 > crop.x + crop.w
                || project_point.1 < crop.y
                || project_point.1 > crop.y + crop.h
            {
                return;
            }
        }
        let current = self.project.blur_at(self.playhead);
        let mode = if self.blur_draw_mode {
            Some(BlurDragMode::Draw)
        } else if let Some(region) = current {
            self.blur_screen_rect(region).and_then(|rect| {
                let x = f32_of(rect.origin.x);
                let y = f32_of(rect.origin.y);
                let w = f32_of(rect.size.width);
                let h = f32_of(rect.size.height);
                let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
                if let Some((index, _)) = corners.iter().enumerate().find(|(_, corner)| {
                    (pointer.0 - corner.0).powi(2) + (pointer.1 - corner.1).powi(2) <= 100.0
                }) {
                    return Some(BlurDragMode::Resize(index));
                }
                let inside = match region.shape {
                    BlurShape::Rectangle => {
                        pointer.0 >= x && pointer.0 <= x + w && pointer.1 >= y && pointer.1 <= y + h
                    }
                    BlurShape::Ellipse => {
                        let nx = (pointer.0 - (x + w * 0.5)) / (w * 0.5).max(1.0);
                        let ny = (pointer.1 - (y + h * 0.5)) / (h * 0.5).max(1.0);
                        nx * nx + ny * ny <= 1.0
                    }
                };
                if inside {
                    Some(BlurDragMode::Move)
                } else {
                    None
                }
            })
        } else {
            None
        };
        let Some(mode) = mode else { return };
        let created = mode == BlurDragMode::Draw;
        self.push_undo();
        self.blur_undo = true;
        let mut region = current.unwrap_or_default();
        if created {
            region.x = project_point.0;
            region.y = project_point.1;
            region.w = 0.0;
            region.h = 0.0;
            self.project.set_blur_at(self.playhead, region);
            self.status = "Drag to draw the blur mask".to_string();
        }
        self.blur_drag = Some(BlurDrag {
            mode,
            start_project: project_point,
            region,
            created,
        });
        self.inspector_dropdown = None;
        cx.stop_propagation();
        cx.notify();
    }

    fn update_blur_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.blur_drag else { return };
        if event.pressed_button.is_none() {
            self.finish_blur_drag(cx);
            return;
        }
        let Some(pointer) = self.blur_project_point(event.position) else {
            return;
        };
        let region = match drag.mode {
            BlurDragMode::Draw => {
                self.blur_rect_from_points(drag.start_project, pointer, drag.region)
            }
            BlurDragMode::Move => {
                let crop = self.project.crop.clamped();
                let max_x = (crop.x + crop.w - drag.region.w).max(crop.x);
                let max_y = (crop.y + crop.h - drag.region.h).max(crop.y);
                BlurRegion {
                    x: (drag.region.x + pointer.0 - drag.start_project.0).clamp(crop.x, max_x),
                    y: (drag.region.y + pointer.1 - drag.start_project.1).clamp(crop.y, max_y),
                    ..drag.region
                }
            }
            BlurDragMode::Resize(index) => {
                let r = drag.region;
                let corners = [
                    (r.x, r.y),
                    (r.x + r.w, r.y),
                    (r.x + r.w, r.y + r.h),
                    (r.x, r.y + r.h),
                ];
                let fixed = corners[(index + 2) % 4];
                self.blur_rect_from_points(fixed, pointer, drag.region)
            }
        };
        self.project.set_blur_at(self.playhead, region);
        // The revision changes when the drag is committed; force each interim
        // geometry update through the latest-frame worker as well.
        self.last_preview_key = None;
        self.request_preview(true);
        cx.notify();
    }

    fn finish_blur_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.blur_drag.take() else {
            return;
        };
        if drag.created {
            // A click still creates a small useful mask instead of losing the
            // region to a zero-area rectangle.
            if let Some(mut region) = self.project.blur_at(self.playhead) {
                let crop = self.project.crop.clamped();
                region.w = region.w.max(6.0 / self.project.width.max(1) as f32);
                region.h = region.h.max(6.0 / self.project.height.max(1) as f32);
                region.x = region.x.min(crop.x + crop.w - region.w).max(crop.x);
                region.y = region.y.min(crop.y + crop.h - region.h).max(crop.y);
                self.project.set_blur_at(self.playhead, region);
            }
            self.blur_draw_mode = false;
            self.status =
                "Blur mask drawn — drag to move, corners to resize, Key to animate".to_string();
        }
        if self.blur_undo {
            self.mark_dirty(cx, true);
        }
        self.blur_undo = false;
        self.request_preview(false);
        cx.notify();
    }

    fn begin_gizmo_drag(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(clip_id) = self.primary_selection() else {
            return;
        };
        let Some(clip) = self.project.clip(clip_id).map(|(_, clip)| clip.clone()) else {
            return;
        };
        if clip.kind == MediaKind::Audio {
            return;
        }
        let Some(shape) = self.gizmo_shape_for(&clip) else {
            return;
        };
        let position = (f32_of(event.position.x), f32_of(event.position.y));
        let Some(mode) = self.gizmo_hit(&shape, position) else {
            return;
        };
        let center = shape.center;
        let dx = position.0 - center.0;
        let dy = position.1 - center.1;
        let theta = -shape.rotation.to_radians();
        let rotated_x = dx * theta.cos() - dy * theta.sin();
        let rotated_y = dx * theta.sin() + dy * theta.cos();
        let elapsed = (self.playhead - clip.start).max(0.0);
        let sample = clip.transform_at(elapsed);
        self.gizmo_drag = Some(GizmoDrag {
            clip: clip_id,
            mode,
            start_pointer: position,
            start_scale: sample.scale,
            start_rotation: sample.rotation,
            start_offset: (sample.offset_x, sample.offset_y),
            start_skew: sample.skew,
            start_morph_x: sample.morph_x,
            start_morph_y: sample.morph_y,
            center,
            start_local: (rotated_x - rotated_y * shape.skew_tan, rotated_y),
            start_half: shape.half,
            start_distance: (dx * dx + dy * dy).sqrt().max(1.0),
            start_angle: dy.atan2(dx),
        });
        self.gizmo_undo = false;
        self.gizmo_changed = false;
        self.push_undo();
        self.gizmo_undo = true;
        cx.stop_propagation();
        cx.notify();
    }

    fn update_gizmo_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.gizmo_drag else { return };
        let position = (f32_of(event.position.x), f32_of(event.position.y));
        if (position.0 - drag.start_pointer.0).abs() > 0.01
            || (position.1 - drag.start_pointer.1).abs() > 0.01
        {
            self.gizmo_changed = true;
        }
        let Some(clip) = self.project.clip(drag.clip).map(|(_, c)| c.clone()) else {
            self.gizmo_drag = None;
            return;
        };
        let Some(shape) = self.gizmo_shape_for(&clip) else {
            return;
        };
        let (scale, rotation, offset_x, offset_y, skew, morph_x, morph_y) = match drag.mode {
            GizmoMode::Move => {
                let dx = (position.0 - drag.start_pointer.0) / shape.fit.2;
                let dy = (position.1 - drag.start_pointer.1) / shape.fit.3;
                let mut offset_x = drag.start_offset.0 + dx;
                let mut offset_y = drag.start_offset.1 + dy;
                if self.gizmo_snap {
                    // Snap the layer edges (and centre) to the frame edges.
                    let half_x = (shape.half.0 / shape.fit.2.max(1.0)).abs();
                    let half_y = (shape.half.1 / shape.fit.3.max(1.0)).abs();
                    let tolerance = 0.012;
                    let left = 0.5 + offset_x - half_x;
                    let right = 0.5 + offset_x + half_x;
                    if left.abs() < tolerance {
                        offset_x = half_x - 0.5;
                    } else if (right - 1.0).abs() < tolerance {
                        offset_x = 0.5 - half_x;
                    } else if (0.5 + offset_x - 0.5).abs() < tolerance {
                        offset_x = 0.0;
                    }
                    let top = 0.5 + offset_y - half_y;
                    let bottom = 0.5 + offset_y + half_y;
                    if top.abs() < tolerance {
                        offset_y = half_y - 0.5;
                    } else if (bottom - 1.0).abs() < tolerance {
                        offset_y = 0.5 - half_y;
                    } else if (0.5 + offset_y - 0.5).abs() < tolerance {
                        offset_y = 0.0;
                    }
                }
                (
                    drag.start_scale,
                    drag.start_rotation,
                    offset_x,
                    offset_y,
                    drag.start_skew,
                    drag.start_morph_x,
                    drag.start_morph_y,
                )
            }
            GizmoMode::Scale => {
                let dx = position.0 - drag.center.0;
                let dy = position.1 - drag.center.1;
                let distance = (dx * dx + dy * dy).sqrt();
                (
                    (drag.start_scale * distance / drag.start_distance).clamp(0.05, 20.0),
                    drag.start_rotation,
                    drag.start_offset.0,
                    drag.start_offset.1,
                    drag.start_skew,
                    drag.start_morph_x,
                    drag.start_morph_y,
                )
            }
            GizmoMode::Rotate => {
                let angle = (position.1 - drag.center.1).atan2(position.0 - drag.center.0);
                let delta = (angle - drag.start_angle).to_degrees();
                (
                    drag.start_scale,
                    drag.start_rotation + delta,
                    drag.start_offset.0,
                    drag.start_offset.1,
                    drag.start_skew,
                    drag.start_morph_x,
                    drag.start_morph_y,
                )
            }
            GizmoMode::MorphX => {
                let theta = -drag.start_rotation.to_radians();
                let dx = position.0 - drag.center.0;
                let dy = position.1 - drag.center.1;
                let rotated_x = dx * theta.cos() - dy * theta.sin();
                let rotated_y = dx * theta.sin() + dy * theta.cos();
                let local_x = rotated_x - rotated_y * drag.start_skew.to_radians().tan();
                let ratio = if drag.start_local.0.abs() > 1e-3 {
                    local_x / drag.start_local.0
                } else {
                    1.0
                };
                (
                    drag.start_scale,
                    drag.start_rotation,
                    drag.start_offset.0,
                    drag.start_offset.1,
                    drag.start_skew,
                    (drag.start_morph_x * ratio).clamp(0.05, 20.0),
                    drag.start_morph_y,
                )
            }
            GizmoMode::MorphY => {
                let theta = -drag.start_rotation.to_radians();
                let dx = position.0 - drag.center.0;
                let dy = position.1 - drag.center.1;
                let rotated_y = dx * theta.sin() + dy * theta.cos();
                let ratio = if drag.start_local.1.abs() > 1e-3 {
                    rotated_y / drag.start_local.1
                } else {
                    1.0
                };
                (
                    drag.start_scale,
                    drag.start_rotation,
                    drag.start_offset.0,
                    drag.start_offset.1,
                    drag.start_skew,
                    drag.start_morph_x,
                    (drag.start_morph_y * ratio).clamp(0.05, 20.0),
                )
            }
            GizmoMode::Skew => {
                let theta = -drag.start_rotation.to_radians();
                let dx = position.0 - drag.center.0;
                let dy = position.1 - drag.center.1;
                let rotated_x = dx * theta.cos() - dy * theta.sin();
                let angle = rotated_x.atan2(drag.start_half.1.max(1.0)).to_degrees();
                (
                    drag.start_scale,
                    drag.start_rotation,
                    drag.start_offset.0,
                    drag.start_offset.1,
                    angle.clamp(-80.0, 80.0),
                    drag.start_morph_x,
                    drag.start_morph_y,
                )
            }
        };
        let elapsed = (self.playhead - clip.start).max(0.0);
        if clip.keys.is_empty() {
            self.project.set_transform_full(
                drag.clip, scale, rotation, offset_x, offset_y, skew, morph_x, morph_y,
            );
        } else {
            let sample = clip.transform_at(elapsed);
            let ease = clip.key_ease;
            self.project.upsert_transform_key_full(
                drag.clip,
                elapsed,
                scale,
                rotation,
                offset_x,
                offset_y,
                sample.opacity,
                skew,
                morph_x,
                morph_y,
                ease,
            );
        }
        self.request_preview(true);
        cx.notify();
    }

    fn finish_gizmo_drag(&mut self, cx: &mut Context<Self>) {
        let changed = self.gizmo_changed;
        self.gizmo_changed = false;
        let Some(drag) = self.gizmo_drag.take() else {
            return;
        };
        if self.gizmo_undo {
            self.mark_dirty(cx, true);
        }
        self.request_preview(false);
        cx.notify();
        if changed {
            self.retrack_motion_if_calculated(drag.clip, cx);
        }
    }

    fn panel_header(
        &mut self,
        panel: DetachedPanel,
        meta: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detached_here = self
            .detached_window
            .map(|handle| Some(handle.window_id()) == self.render_window_id)
            .unwrap_or(false);
        let (icon, title) = match panel {
            DetachedPanel::Preview => (Icon::Grid, "Composition"),
            DetachedPanel::Timeline => (Icon::PanelBottom, "Timeline"),
        };
        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(TAB_H))
            .w_full()
            .px_3()
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(line_soft())
            .child(
                div()
                    .w(px(22.))
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .bg(ghost())
                    .child(icon.el(13.).text_color(rgb(ACCENT))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(title)),
            )
            .when_some(meta, |el, meta| {
                el.child(div().text_xs().text_color(rgb(FAINT)).child("·"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .truncate()
                            .child(SharedString::from(meta)),
                    )
            })
            .child(div().flex_1());

        let icon_action = |id: (&'static str, usize), icon: Icon| {
            div()
                .id(id)
                .w(px(22.))
                .h(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(MUTED))
                .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                .child(icon.el(13.))
        };

        if detached_here {
            bar = bar.child(
                div()
                    .id(("rejoin", panel as usize))
                    .h(px(22.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .bg(ghost())
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                    .child(Icon::PanelLeft.el(12.))
                    .child("Rejoin")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            this.detached_window = None;
                            this.detached_panel = None;
                            this.show_preview = true;
                            this.show_timeline = true;
                            cx.notify();
                            window.remove_window();
                        }),
                    ),
            );
        } else {
            bar = bar
                .child(
                    icon_action(("detach", panel as usize), Icon::ExternalLink)
                        .tooltip(tooltip_for("Detach panel to a separate window"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                this.detach_panel(panel, cx);
                                cx.stop_propagation();
                            }),
                        ),
                )
                .child(
                    icon_action(("hide-panel", panel as usize), Icon::Close)
                        .tooltip(tooltip_for("Hide panel"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                match panel {
                                    DetachedPanel::Preview => this.show_preview = false,
                                    DetachedPanel::Timeline => this.show_timeline = false,
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                );
        }
        bar.into_any_element()
    }

    fn detach_panel(&mut self, panel: DetachedPanel, cx: &mut Context<Self>) {
        if self.detached_window.is_some() {
            self.rejoin_panel(cx);
        }
        let weak = cx.entity().downgrade();
        // Defer: opening a window draws it immediately, and the mirror panel
        // must not read the editor while this update still holds it.
        cx.defer(move |app| {
            let (width, height) = match panel {
                DetachedPanel::Preview => (960.0, 620.0),
                DetachedPanel::Timeline => (1100.0, 380.0),
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(width), px(height)),
                    app,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("Qdit — {}", panel.title()).into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                window_min_size: Some(size(px(520.), px(260.))),
                ..Default::default()
            };
            let weak_inner = weak.clone();
            let handle = app.open_window(options, move |_, cx| {
                let editor = weak_inner
                    .upgrade()
                    .expect("editor entity should still exist");
                cx.new(move |cx| MirrorPanel::new(editor, panel, cx))
            });
            match handle {
                Ok(handle) => {
                    let _ = weak.update(app, move |editor, cx| {
                        editor.detached_window = Some(handle.into());
                        editor.detached_panel = Some(panel);
                        editor.show_preview = true;
                        editor.show_timeline = true;
                        editor.status = format!("{} detached", panel.title());
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = weak.update(app, move |editor, cx| {
                        editor.error = Some(format!("could not detach panel: {err:#}"));
                        cx.notify();
                    });
                }
            }
        });
        self.status = format!("Opening {} window…", panel.title());
        cx.notify();
    }

    fn rejoin_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.detached_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        self.detached_panel = None;
        self.show_preview = true;
        self.show_timeline = true;
        self.status = "Panels rejoined".to_string();
        cx.notify();
    }

    fn detached_placeholder(&mut self, panel: DetachedPanel, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .bg(rgb(BG))
            .border_1()
            .border_color(with_alpha(BG, 0))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(TEXT))
                    .child(format!("{} is open in a separate window", panel.title())),
            )
            .child(
                div()
                    .id(("placeholder-rejoin", panel as usize))
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(ghost())
                    .border_1()
                    .border_color(line_soft())
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(ACCENT))
                    .child("Rejoin here")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.rejoin_panel(cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    fn splitter(&mut self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("panel-splitter")
            .h(px(6.))
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_row_resize()
            .child(div().w(px(64.)).h(px(2.)).rounded_full().bg(line_soft()))
            .hover(|style| style.bg(accent_soft()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.splitter_drag = true;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(self.project.clone());
        // Bound history so very large projects cannot grow RAM without limit.
        if self.undo_stack.len() > 100 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn restore_project(&mut self, project: Project, cx: &mut Context<Self>, status: &str) {
        self.stop_playback();
        self.project = project;
        self.blur_draw_mode = false;
        self.blur_drag = None;
        self.inspector_dropdown = None;
        self.selection.retain(|id| self.project.clip(*id).is_some());
        self.revision += 1;
        self.audio_mix_due = None;
        let audio_key = audio::mix_key(&self.project);
        if self
            .audio_cache
            .as_ref()
            .map(|(_, key)| *key != audio_key)
            .unwrap_or(true)
        {
            if let Some((path, _)) = self.audio_cache.take() {
                let _ = std::fs::remove_file(path);
            }
            self.audio_levels = None;
        }
        self.preview_size = preview_dims(&self.project);
        self.preview_reset = true;
        self.release_unused_media();
        self.refresh_missing_assets();
        // Deleting a clip releases its media; undo/redo may bring that clip
        // back, so quietly refill anything the restored project needs.
        let missing: Vec<PathBuf> = self
            .project
            .media_paths()
            .into_iter()
            .filter(|path| self.assets.get(path).is_none())
            .collect();
        if !missing.is_empty() {
            self.spawn_asset_load(missing, false, None);
        }
        self.persist();
        self.request_preview(false);
        self.request_audio_mix();
        self.status = status.to_string();
        cx.notify();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.undo_stack.pop() else {
            self.status = "Nothing to undo".to_string();
            cx.notify();
            return;
        };
        self.redo_stack.push(self.project.clone());
        self.restore_project(previous, cx, "Undo");
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        let Some(next) = self.redo_stack.pop() else {
            self.status = "Nothing to redo".to_string();
            cx.notify();
            return;
        };
        self.undo_stack.push(self.project.clone());
        self.restore_project(next, cx, "Redo");
    }

    fn snap_time(&self, time: f64, exclude: Option<ClipId>) -> f64 {
        if !self.snap_enabled {
            return time;
        }
        let threshold = 8.0 / self.pps.max(1.0) as f64;
        self.project
            .nearest_snap(time, self.playhead, exclude, threshold)
    }

    fn toggle_snap(&mut self, cx: &mut Context<Self>) {
        self.snap_enabled = !self.snap_enabled;
        self.save_layout();
        self.status = if self.snap_enabled {
            "Snapping enabled".to_string()
        } else {
            "Snapping disabled".to_string()
        };
        cx.notify();
    }

    fn toggle_gizmo_snap(&mut self, cx: &mut Context<Self>) {
        self.gizmo_snap = !self.gizmo_snap;
        self.save_layout();
        self.status = if self.gizmo_snap {
            "Gizmo snap to frame edges enabled".to_string()
        } else {
            "Gizmo snap to frame edges disabled".to_string()
        };
        cx.notify();
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>, persist: bool) {
        // Keyframe sync is cheap and idempotent; do it here as a safety net for
        // every edit path, then bump the revision the caches key off.
        self.project.sync_all_key_children();
        self.revision += 1;
        // Visual edits must not throw away a perfectly good mix. Invalidate
        // only when the audio-relevant project state actually changed.
        let audio_key = audio::mix_key(&self.project);
        if self
            .audio_cache
            .as_ref()
            .map(|(_, key)| *key != audio_key)
            .unwrap_or(true)
        {
            if let Some((path, _)) = self.audio_cache.take() {
                let _ = std::fs::remove_file(path);
            }
            self.audio_levels = None;
        }
        self.preview_reset = true;
        self.request_preview(false);
        self.request_audio_mix();
        if persist {
            self.persist();
        }
        cx.notify();
    }

    fn persist(&mut self) {
        let path = dirs::config_dir().join("autosave.json");
        if let Ok(text) = serde_json::to_string(&self.project) {
            let _ = std::fs::write(path, text);
        }
    }

    fn load_autosave() -> Option<Project> {
        let path = dirs::config_dir().join("autosave.json");
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<Project>(&text).ok()
    }

    // ------------------------------------------------------------ asset load

    /// True while a mix is running or waiting for its debounce window.
    fn audio_pending(&self) -> bool {
        self.audio_mixing || self.audio_mix_due.is_some()
    }

    /// Pending assets include audio whose waveform/mix is still being built.
    /// Playback waits for those so audio never starts ahead of the mix.
    fn pending_audio(&self) -> bool {
        if self.audio_pending() {
            return true;
        }
        self.pending_assets.iter().any(|path| {
            self.assets
                .get(path)
                .map(|asset| asset.media.has_usable_audio())
                .unwrap_or_else(|| !crate::media::is_image_path(path))
        })
    }

    /// True while a requested playback is waiting on audio processing.
    fn audio_locked(&self) -> bool {
        self.resume_after_loading && self.pending_audio()
    }

    /// A pending asset that is currently visible in the camera frame.
    fn pending_in_viewport(&self) -> Option<PathBuf> {
        let any_solo = self.project.tracks.iter().any(|track| track.solo);
        for track in &self.project.tracks {
            if track.kind != TrackKind::Video || track.hidden || (any_solo && !track.solo) {
                continue;
            }
            if let Some(clip) = track.clip_at(self.playhead)
                && self.pending_assets.contains(&clip.path)
            {
                return Some(clip.path.clone());
            }
        }
        None
    }

    fn loading_stage(&self, path: &PathBuf) -> &'static str {
        if self.assets.get(path).is_some() {
            "Building thumbnail and waveform"
        } else {
            "Probing media"
        }
    }

    fn current_loading_asset(&self) -> Option<PathBuf> {
        let mut pending: Vec<&PathBuf> = self.pending_assets.iter().collect();
        pending.sort_by_key(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        });
        pending.first().map(|path| (*path).clone())
    }

    fn desaturate_if_pending(&self, data: &mut [u8]) {
        if self.pending_in_viewport().is_some() {
            desaturate_bgra(data);
        }
    }

    fn spawn_asset_load(
        &mut self,
        paths: Vec<PathBuf>,
        append: bool,
        target: Option<(TrackId, f64)>,
    ) {
        if paths.is_empty() {
            return;
        }
        if append {
            self.push_undo();
        }
        if self.pending_assets.is_empty() {
            self.loading_total = 0;
            self.loading_done = 0;
        }
        self.loading_total = self.loading_total.saturating_add(paths.len());
        let audio_incoming = paths.iter().any(|path| !crate::media::is_image_path(path));
        for path in &paths {
            self.pending_assets.insert(path.clone());
        }
        if audio_incoming && self.playing {
            self.stop_playback();
            self.resume_after_loading = true;
        }
        self.status = format!("Preparing {} asset(s)", paths.len());
        self.last_spin = Instant::now();
        let assets = self.assets.clone();
        let tx = self.ui_tx.clone();
        let hw_args = self.decode_args();
        std::thread::spawn(move || {
            let probed: Vec<(PathBuf, bool)> = paths
                .par_iter()
                .map(|path| match assets.probe_asset(path) {
                    Ok(asset) => {
                        let _ = tx.send(UiMsg::AssetReady(
                            path.clone(),
                            asset,
                            append,
                            target.clone(),
                        ));
                        (path.clone(), true)
                    }
                    Err(err) => {
                        let _ = tx.send(UiMsg::AssetFailed(path.clone(), format!("{err:#}")));
                        (path.clone(), false)
                    }
                })
                .collect();
            probed
                .par_iter()
                .filter(|(_, ok)| *ok)
                .for_each(|(path, _)| {
                    assets.cache_art(path, hw_args.as_deref());
                    let _ = tx.send(UiMsg::AssetCached(path.clone()));
                });
        });
    }

    fn sync_thumbs(&mut self) {
        let mut updates = Vec::new();
        for path in self.project.media_paths() {
            if self.thumbs.contains_key(&path) && self.filmstrips.contains_key(&path) {
                continue;
            }
            if let Some(asset) = self.assets.get(&path) {
                updates.push((path, asset));
            }
        }
        for (path, asset) in updates {
            self.sync_thumb_for(&path, &asset);
        }
    }

    fn sync_thumb_for(&mut self, path: &PathBuf, asset: &Arc<crate::assets::Asset>) {
        if !self.thumbs.contains_key(path)
            && let Some(thumb) = &asset.thumb
            && let Some(image) = bgra_image(thumb.width, thumb.height, thumb.bgra.as_ref().clone())
        {
            self.thumbs.insert(path.clone(), image);
        }
        if !self.filmstrips.contains_key(path) && !asset.filmstrip.is_empty() {
            let images: Vec<Arc<RenderImage>> = asset
                .filmstrip
                .iter()
                .filter_map(|frame| {
                    bgra_image(frame.width, frame.height, frame.bgra.as_ref().clone())
                })
                .collect();
            if !images.is_empty() {
                self.filmstrips.insert(path.clone(), images);
            }
        }
    }

    /// Recompute which project media cannot currently be opened. This is a
    /// cheap stat per distinct path and only runs when the project changes, so
    /// drawing the timeline never touches the filesystem.
    fn refresh_missing_assets(&mut self) {
        self.missing_assets = self
            .project
            .media_paths()
            .into_iter()
            .filter(|path| !path.is_file())
            .collect();
    }

    /// Drop cached media and draw-ready images whose path is no longer used by
    /// the project (or waiting in the import queue).
    fn release_unused_media(&mut self) {
        let mut keep: HashSet<PathBuf> = self.project.media_paths().into_iter().collect();
        // An import still in flight is not in the project yet, so it must not be
        // evicted just because an unrelated clip was deleted.
        keep.extend(self.pending_assets.iter().cloned());
        self.assets.retain_paths(&keep);
        let mut retired = Vec::new();
        self.thumbs.retain(|path, image| {
            if keep.contains(path) {
                true
            } else {
                retired.push(image.clone());
                false
            }
        });
        self.filmstrips.retain(|path, images| {
            if keep.contains(path) {
                true
            } else {
                retired.extend(images.iter().cloned());
                false
            }
        });
        self.retire_images(retired);
        crate::ff::decoder_pool().retain_paths(&keep);
    }

    fn release_media_path(&mut self, path: &Path) {
        self.assets.remove(path);
        let mut retired = Vec::new();
        if let Some(image) = self.thumbs.remove(path) {
            retired.push(image);
        }
        if let Some(images) = self.filmstrips.remove(path) {
            retired.extend(images);
        }
        self.retire_images(retired);
        crate::ff::decoder_pool().remove_path(path);
    }

    // ---------------------------------------------------------------- preview

    fn set_project_fps(&mut self, fps: f32, cx: &mut Context<Self>) {
        let fps = fps.clamp(1.0, 240.0);
        if (self.project.fps - fps).abs() < 1e-4 {
            return;
        }
        self.push_undo();
        self.project.fps = fps;
        self.preview_reset = true;
        self.persist();
        self.request_preview(false);
        self.status = format!("Project fps: {fps:.3}");
        cx.notify();
    }

    fn step_project_fps(&mut self, forward: bool, cx: &mut Context<Self>) {
        const RATES: [f32; 10] = [
            23.976, 24.0, 25.0, 29.97, 30.0, 48.0, 50.0, 59.94, 60.0, 120.0,
        ];
        let current = self.project.fps;
        let index = RATES
            .iter()
            .position(|rate| (rate - current).abs() < 0.02)
            .unwrap_or_else(|| {
                RATES
                    .iter()
                    .position(|rate| *rate > current)
                    .unwrap_or(RATES.len() - 1)
            });
        let next = if forward {
            (index + 1) % RATES.len()
        } else {
            (index + RATES.len() - 1) % RATES.len()
        };
        self.set_project_fps(RATES[next], cx);
    }

    fn text_editing(&self) -> bool {
        self.fps_edit.is_some()
            || self.settings_size_edit.is_some()
            || self.settings_crop_edit.is_some()
            || self.props_edit.is_some()
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.show_settings = true;
        self.show_export = false;
        self.show_props = false;
        self.show_integration = false;
        self.props_edit = None;
        self.settings_size_edit = None;
        self.settings_crop_edit = None;
        self.settings_asset_dropdown = false;
        cx.notify();
    }

    fn set_project_resolution(&mut self, width: u32, height: u32, cx: &mut Context<Self>) {
        let width = width.clamp(16, 16384) & !1;
        let height = height.clamp(16, 16384) & !1;
        if width == self.project.width
            && height == self.project.height
            && self.project.crop.is_full()
        {
            return;
        }
        self.push_undo();
        self.project.width = width;
        self.project.height = height;
        self.project.crop = CropRect::default();
        self.settings_crop_edit = None;
        self.preview_size = preview_dims(&self.project);
        self.assets.clear_scaled();
        self.preview_reset = true;
        self.persist();
        self.request_preview(false);
        self.status = format!("Project resolution: {width}×{height}");
        cx.notify();
    }

    fn begin_crop_edit(&mut self, cx: &mut Context<Self>) {
        let (x, y, w, h) = self.project.crop_pixels();
        self.settings_crop_edit = Some(format!("{x},{y},{w},{h}"));
        cx.notify();
    }

    fn commit_crop_edit(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.settings_crop_edit.take() else {
            return;
        };
        let cleaned = text.replace(['x', 'X', '*', ' '], ",");
        let parts: Vec<u32> = cleaned
            .split(',')
            .filter(|part| !part.trim().is_empty())
            .filter_map(|part| part.trim().parse::<u32>().ok())
            .collect();
        if parts.len() != 4 {
            self.status = "Crop must be X,Y,WIDTH,HEIGHT in pixels".to_string();
            cx.notify();
            return;
        }
        self.set_project_crop(parts[0], parts[1], parts[2], parts[3], cx);
    }

    fn set_project_crop(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        cx: &mut Context<Self>,
    ) {
        let before = self.project.crop_pixels();
        let mut probe = self.project.clone();
        probe.set_crop_pixels(x, y, width, height);
        let after = probe.crop_pixels();
        if before == after {
            self.settings_crop_edit = None;
            cx.notify();
            return;
        }
        self.push_undo();
        self.project.crop = probe.crop;
        self.settings_crop_edit = None;
        self.preview_size = preview_dims(&self.project);
        self.assets.clear_scaled();
        self.preview_reset = true;
        self.persist();
        self.request_preview(false);
        self.status = format!(
            "Project crop: {}×{} at {},{}",
            after.2, after.3, after.0, after.1
        );
        cx.notify();
    }

    fn reset_project_crop(&mut self, cx: &mut Context<Self>) {
        if self.project.crop.is_full() {
            return;
        }
        self.push_undo();
        self.project.crop = CropRect::default();
        self.settings_crop_edit = None;
        self.preview_size = preview_dims(&self.project);
        self.assets.clear_scaled();
        self.preview_reset = true;
        self.persist();
        self.request_preview(false);
        self.status = "Project crop reset".to_string();
        cx.notify();
    }

    fn apply_asset_resolution(&mut self, path: &PathBuf, cx: &mut Context<Self>) {
        self.settings_asset_dropdown = false;
        let Some(asset) = self.assets.get(path) else {
            self.status = "Asset is still loading".to_string();
            cx.notify();
            return;
        };
        if asset.media.width < 16 || asset.media.height < 16 {
            self.status = "That asset has no usable frame size".to_string();
            cx.notify();
            return;
        }
        self.set_project_resolution(asset.media.width, asset.media.height, cx);
    }

    fn begin_size_edit(&mut self, cx: &mut Context<Self>) {
        self.settings_size_edit = Some(format!("{}x{}", self.project.width, self.project.height));
        cx.notify();
    }

    fn commit_size_edit(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.settings_size_edit.take() else {
            return;
        };
        let cleaned = text.replace(['x', 'X', '*', ' '], ",");
        let parts: Vec<&str> = cleaned
            .split(',')
            .filter(|part| !part.trim().is_empty())
            .collect();
        if parts.len() != 2 {
            self.status = "Resolution must be WIDTHxHEIGHT (e.g. 1920x1080)".to_string();
            cx.notify();
            return;
        }
        let width = parts[0].trim().parse::<u32>();
        let height = parts[1].trim().parse::<u32>();
        match (width, height) {
            (Ok(width), Ok(height)) if width >= 16 && height >= 16 => {
                self.set_project_resolution(width, height, cx);
            }
            _ => {
                self.status = "Resolution must be at least 16x16".to_string();
                cx.notify();
            }
        }
    }

    fn begin_fps_edit(&mut self, cx: &mut Context<Self>) {
        self.fps_edit = Some(fps_text(self.project.fps));
        cx.notify();
    }

    fn commit_fps_edit(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.fps_edit.take() else {
            return;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            cx.notify();
            return;
        }
        match trimmed.parse::<f32>() {
            Ok(value) if value.is_finite() && value >= 1.0 => {
                // Any rate >= 1 fps is allowed; cap at a practical maximum.
                self.set_project_fps(value.min(1000.0), cx);
            }
            _ => {
                self.status = "Frame rate must be a number >= 1".to_string();
                cx.notify();
            }
        }
    }

    fn handle_fps_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if let Some(field) = self.props_edit.as_ref().map(|edit| edit.field) {
            match key {
                "enter" => self.commit_prop_edit(cx),
                "escape" => {
                    self.props_edit = None;
                    self.status = "Property edit cancelled".to_string();
                    cx.notify();
                }
                "backspace" => {
                    if let Some(edit) = &mut self.props_edit {
                        edit.text.pop();
                    }
                    cx.notify();
                }
                _ => {
                    let Some(ch) = event.keystroke.key_char.as_deref() else {
                        return;
                    };
                    let numeric = field != ProjectProp::Name;
                    let accepted = if numeric {
                        ch.chars().all(|c| {
                            c.is_ascii_digit() || c == '.' || c == '-' || c == ',' || c == ' '
                        })
                    } else {
                        !ch.is_empty() && !ch.chars().any(|c| c.is_control())
                    };
                    let limit = if numeric { 32 } else { 80 };
                    if accepted
                        && let Some(edit) = &mut self.props_edit
                        && edit.text.len() < limit
                    {
                        edit.text.push_str(ch);
                        cx.notify();
                    }
                }
            }
            return;
        }
        if self.fps_edit.is_none() {
            if key == "escape" && self.blur_draw_mode {
                self.blur_draw_mode = false;
                self.status = "Blur drawing cancelled".to_string();
                cx.notify();
                return;
            }
            if let Some(text) = &mut self.settings_size_edit {
                match key {
                    "enter" => self.commit_size_edit(cx),
                    "escape" => {
                        self.settings_size_edit = None;
                        cx.notify();
                    }
                    "backspace" => {
                        text.pop();
                        cx.notify();
                    }
                    _ => {
                        if let Some(ch) = event.keystroke.key_char.as_deref() {
                            if !ch.is_empty()
                                && ch.chars().all(|c| {
                                    c.is_ascii_digit()
                                        || c == 'x'
                                        || c == 'X'
                                        || c == '*'
                                        || c == ' '
                                })
                                && text.len() < 14
                            {
                                text.push_str(ch);
                                cx.notify();
                            }
                        }
                    }
                }
                return;
            }
            if let Some(text) = &mut self.settings_crop_edit {
                match key {
                    "enter" => self.commit_crop_edit(cx),
                    "escape" => {
                        self.settings_crop_edit = None;
                        cx.notify();
                    }
                    "backspace" => {
                        text.pop();
                        cx.notify();
                    }
                    _ => {
                        if let Some(ch) = event.keystroke.key_char.as_deref() {
                            if !ch.is_empty()
                                && ch.chars().all(|c| {
                                    c.is_ascii_digit()
                                        || c == ','
                                        || c == 'x'
                                        || c == 'X'
                                        || c == '*'
                                        || c == ' '
                                })
                                && text.len() < 24
                            {
                                text.push_str(ch);
                                cx.notify();
                            }
                        }
                    }
                }
                return;
            }
            if self.show_settings && key == "escape" {
                self.show_settings = false;
                self.settings_asset_dropdown = false;
                cx.notify();
            }
            if self.show_props && key == "escape" {
                self.show_props = false;
                self.props_edit = None;
                cx.notify();
            }
            if self.project_viewer.is_some() && key == "escape" {
                self.project_viewer = None;
                cx.notify();
            }
            if self.show_integration && key == "escape" {
                self.dismiss_integration(cx);
            }
            return;
        }
        match key {
            "enter" => self.commit_fps_edit(cx),
            "escape" => {
                self.fps_edit = None;
                self.status = "Frame rate edit cancelled".to_string();
                cx.notify();
            }
            "backspace" => {
                if let Some(text) = &mut self.fps_edit {
                    text.pop();
                }
                cx.notify();
            }
            _ => {
                let Some(ch) = event.keystroke.key_char.as_deref() else {
                    return;
                };
                if ch.is_empty() || !ch.chars().all(|c| c.is_ascii_digit() || c == '.') {
                    return;
                }
                if let Some(text) = &mut self.fps_edit {
                    if text.len() < 9 {
                        text.push_str(ch);
                    }
                }
                cx.notify();
            }
        }
    }

    /// Hand images back to GPUI once the frames that still reference them have
    /// been painted.
    ///
    /// GPUI keeps every uploaded image in its sprite atlas until it is dropped,
    /// so replacing a preview frame without dropping the previous one leaks the
    /// whole frame (a 1280x720 image is ~3.7 MB): playback grew by hundreds of
    /// megabytes per run. Two polls is enough for the painted frame to have been
    /// replaced, so the atlas entry is never removed while it is on screen.
    fn retire_images(&mut self, images: impl IntoIterator<Item = Arc<RenderImage>>) {
        for image in images {
            self.retired_images.push((2, image));
        }
    }

    fn retire_preview(
        &mut self,
        preview: Option<Arc<RenderImage>>,
        blur: Option<Arc<RenderImage>>,
    ) {
        self.retire_images(preview.into_iter().chain(blur));
    }

    /// Drop retired images from every window's atlas.
    fn release_retired_images(&mut self, cx: &mut Context<Self>) {
        if self.retired_images.is_empty() {
            return;
        }
        let mut pending = Vec::with_capacity(self.retired_images.len());
        for (polls, image) in std::mem::take(&mut self.retired_images) {
            if polls <= 1 {
                cx.drop_image(image, None);
            } else {
                pending.push((polls - 1, image));
            }
        }
        self.retired_images = pending;
    }

    fn request_preview(&mut self, fast: bool) {
        if self.project.duration() <= 0.0 {
            let preview = self.preview.take();
            let blur = self.preview_blur.take();
            self.retire_preview(preview, blur);
            self.preview_shown = None;
            return;
        }
        let (full_w, full_h) = self.preview_size;
        let (width, height) = if fast {
            (((full_w / 2).max(320)) & !1, ((full_h / 2).max(180)) & !1)
        } else {
            (full_w, full_h)
        };
        let decode = self.decode_args();
        let reset = self.preview_reset;
        // Skip asking for a frame we just requested (playback polls faster
        // than the project frame rate).
        let frame_index = (self.playhead * self.project.fps.max(1.0) as f64).round() as i64;
        let key = (self.revision, frame_index, fast);
        if !reset && self.last_preview_key == Some(key) {
            return;
        }
        self.last_preview_key = Some(key);
        self.preview_reset = false;
        let _token = self.preview_worker.request(
            &self.project,
            self.revision,
            self.playhead,
            width,
            height,
            decode,
            fast,
            reset,
        );
    }

    /// Time of the frame currently displayed by the preview/playback path.
    /// Motion overlays use this instead of the playhead so they never lead the
    /// picture while a scrub or playback frame is still being produced.
    fn displayed_frame_time(&self) -> f64 {
        let fps = self.project.fps.max(1.0) as f64;
        self.preview_shown
            .and_then(|(revision, frame)| (revision == self.revision).then_some(frame as f64 / fps))
            .unwrap_or(self.playhead)
    }

    // --------------------------------------------------------------- playback

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.pending_play {
            self.pending_play = false;
            self.status = "Playback cancelled".to_string();
        } else if self.playing {
            self.stop_playback();
        } else {
            self.start_playback();
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn try_resume_after_loading(&mut self) {
        if self.resume_after_loading && self.pending_assets.is_empty() && !self.audio_pending() {
            self.resume_after_loading = false;
            self.start_playback();
        }
    }

    fn start_playback(&mut self) {
        if self.pending_audio() {
            // A user-initiated play should not sit through the debounce window.
            if self.audio_mix_due.is_some() {
                self.audio_mix_due = Some(Instant::now());
            }
            self.resume_after_loading = true;
            self.status = "Waiting for audio assets to finish processing…".to_string();
            return;
        }
        // A mix is rendered ahead of playback. When there is no fresh one, keep
        // the picture paused (and the UI locked) until it lands instead of
        // playing silently out of sync.
        if self.export_ui.include_audio && audio::has_audio(&self.project, &self.assets) {
            let key = audio::mix_key(&self.project);
            let fresh = self
                .audio_cache
                .as_ref()
                .map(|(_, cached)| *cached == key)
                .unwrap_or(false);
            if !fresh {
                self.resume_after_loading = true;
                self.status = "Preparing the audio mix…".to_string();
                self.request_audio_mix();
                if self.audio_mix_due.is_some() {
                    self.audio_mix_due = Some(Instant::now());
                }
                return;
            }
        }
        self.stop_playback();
        let duration = self.project.duration();
        if duration <= 0.0 {
            self.status = "Nothing to play - import media first".to_string();
            return;
        }
        if self.playhead >= duration - 0.01 {
            self.playhead = 0.0;
        }
        // Do not start the clocks on a frame the user cannot see yet. The
        // preview worker will call `start_playback` again once it lands.
        let frame_index = (self.playhead * self.project.fps.max(1.0) as f64).round() as i64;
        if self.preview_shown != Some((self.revision, frame_index)) {
            self.pending_play = true;
            self.status = "Preparing first frame…".to_string();
            // Force a fresh request: a result requested during playback may
            // have been discarded, and waiting for a result that will never be
            // applied would leave the button stuck.
            self.last_preview_key = None;
            self.request_preview(false);
            return;
        }
        self.pending_play = false;
        let stop = Arc::new(AtomicBool::new(false));
        // A small queue cushions decode jitter; the UI only presents the newest
        // complete frame, so stale frames never accumulate.
        let (tx, rx) = crossbeam_channel::bounded(4);
        let project = self.project.clone();
        let assets = self.assets.clone();
        let decode = self.decode_args();
        let (w, h) = self.preview_size;
        let start = self.playhead;
        let flag = stop.clone();
        // The audio clock is started by the UI only after the playback thread
        // has rendered its first frame. Starting it earlier meant the picture
        // had to catch up from a clock already running, which skipped frames.
        let audio_expected = self.export_ui.include_audio
            && audio::has_audio(&self.project, &self.assets)
            && self
                .audio_cache
                .as_ref()
                .map(|(_, key)| *key == audio::mix_key(&self.project))
                .unwrap_or(false);
        let clock = audio_expected.then(|| Arc::new(audio::PlaybackClock::new()));
        let audio_ready = Arc::new(AtomicBool::new(!audio_expected));
        let audio_active = Arc::new(AtomicBool::new(false));
        let ui_tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let fps = project.fps.max(1.0) as f64;
            // High frame-rate projects can outrun a full-resolution CPU
            // composite, so they play at half size. Lower rates keep native
            // preview quality; the resolution is chosen once so decoders are
            // never restarted mid-playback.
            let scale = if project.fps >= 50.0 { 0.5f32 } else { 1.0 };
            let rw = ((w as f32 * scale).round() as u32 & !1).max(2);
            let rh = ((h as f32 * scale).round() as u32 & !1).max(2);
            let mut renderer = TimelineRenderer::new(project.tracks.len(), rw, rh);
            // Warm the decoders up before the clock starts so the first frame
            // is visible immediately and startup decoding cannot cause an
            // initial burst of skipped frames. `start` is the right frame to
            // show until the clock asks for the next one.
            if !flag.load(Ordering::Relaxed)
                && let Ok(frame) = renderer.render(&project, &assets, start, decode.as_deref())
                && tx.send((frame, start, rw, rh)).is_err()
            {
                return;
            }
            if audio_expected {
                let clock = clock
                    .as_ref()
                    .expect("audio expected without a playback clock")
                    .clone();
                let _ = ui_tx.send(UiMsg::PlaybackAudio {
                    clock,
                    start,
                    stop: flag.clone(),
                    ready: audio_ready.clone(),
                    active: audio_active.clone(),
                });
                // Wait for the device process to be running. The UI poll runs
                // at 30 Hz; allowing it a moment here is cheaper than starting
                // the picture on a clock that has not been created yet.
                let deadline = Instant::now() + Duration::from_millis(1500);
                while !audio_ready.load(Ordering::Relaxed) {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    if Instant::now() >= deadline {
                        audio_active.store(false, Ordering::Relaxed);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if flag.load(Ordering::Relaxed) {
                return;
            }
            let clock = if audio_active.load(Ordering::Relaxed) {
                clock
            } else {
                None
            };
            // Reference used when no audio is playing.
            let wall_start = Instant::now();
            // Smoothed composite cost: a frame is started slightly early so it
            // lands on screen when the clock asks for it instead of one render
            // duration late.
            let mut lead = 0.0f64;
            let mut index = 1u64;
            let mut presented = start;
            // The timeline length cannot change inside this thread's copy of the
            // project; hoist it out of the per-frame loop.
            let end = project.duration();
            loop {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                let due = index as f64 / fps;
                let wait_to = (due - lead).max(0.0);
                let reached = match &clock {
                    Some(clock) => clock.wait_until(wait_to, &flag),
                    None => {
                        let deadline = Duration::from_secs_f64(wait_to);
                        loop {
                            if flag.load(Ordering::Relaxed) {
                                return;
                            }
                            let elapsed = wall_start.elapsed();
                            if elapsed >= deadline {
                                break true;
                            }
                            std::thread::sleep((deadline - elapsed).min(Duration::from_millis(4)));
                        }
                    }
                };
                if !reached {
                    return;
                }
                let t = start + due;
                if t >= end {
                    break;
                }
                let began = Instant::now();
                match renderer.render(&project, &assets, t, decode.as_deref()) {
                    Ok(frame) => {
                        if tx.send((frame, t, rw, rh)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
                let cost = began.elapsed().as_secs_f64();
                lead = (lead * 0.6 + cost * 0.4).min(0.5 / fps);
                presented = t;
                index += 1;
                // When the pipeline fell behind (window drag, disk stall) skip
                // the frames the clock already passed instead of rendering a
                // catch-up burst the UI would throw away anyway.
                if let Some(clock) = &clock
                    && let Some(played) = clock.position()
                {
                    let behind = ((played - due) * fps).floor();
                    if behind > 1.0 {
                        index = index.saturating_add(behind as u64);
                    }
                }
            }
            let _ = tx.send((Vec::new(), presented, rw, rh));
        });
        self.play_stop = Some(stop);
        self.play_rx = Some(rx);
        self.playing = true;
        self.status = "Playing".to_string();
    }

    fn stop_playback(&mut self) {
        if let Some(flag) = self.play_stop.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.play_rx = None;
        if self.playing {
            self.status = "Paused".to_string();
        }
        self.playing = false;
        self.pending_play = false;
        if let Some(child) = self.audio_child.take() {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Start the audio player for a playback run once its first frame is
    /// already on screen, using the clock supplied by the playback thread.
    ///
    /// The player prints its master (audio device) clock as part of its status
    /// report; that is the only trustworthy source for "what is audible right
    /// now", so the video pipeline waits on it instead of a fixed startup
    /// delay that could never match the real launch latency.
    fn start_audio_preview_with_clock(
        &mut self,
        clock: Arc<audio::PlaybackClock>,
        start: f64,
    ) -> bool {
        if let Some(mut child) = self.audio_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if !self.export_ui.include_audio {
            return false;
        }
        let Some(ffplay) = ff::ffplay() else {
            return false;
        };
        if !audio::has_audio(&self.project, &self.assets) {
            return false;
        }
        let Some((path, key)) = self.audio_cache.clone() else {
            self.request_audio_mix();
            return false;
        };
        if key != audio::mix_key(&self.project) {
            self.request_audio_mix();
            return false;
        }
        let mut cmd = ff::app_cmd(&ffplay);
        cmd.args([
            "-nodisp",
            "-autoexit",
            "-hide_banner",
            "-loglevel",
            "info",
            "-stats",
        ])
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        if let Some(stderr) = child.stderr.take() {
            let clock = clock.clone();
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(stderr);
                let mut chunk = [0u8; 4096];
                let mut line: Vec<u8> = Vec::with_capacity(256);
                let push = |line: &mut Vec<u8>| {
                    if let Some(position) = parse_playback_position(line) {
                        clock.report(position);
                    }
                    line.clear();
                };
                loop {
                    let read = match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => read,
                        Err(_) => break,
                    };
                    for &byte in &chunk[..read] {
                        // The status report is redrawn with `\r`, so both
                        // terminators end a line.
                        if byte == b'\r' || byte == b'\n' {
                            push(&mut line);
                        } else if line.len() < 512 {
                            line.push(byte);
                        }
                    }
                }
                push(&mut line);
            });
        }
        self.audio_child = Some(child);
        true
    }

    /// Schedule an audio mix only when the audible project state differs from
    /// the cached one. Bursts of edits are coalesced into a single rebuild.
    fn request_audio_mix(&mut self) {
        if !audio::has_audio(&self.project, &self.assets) {
            self.audio_mix_due = None;
            return;
        }
        let key = audio::mix_key(&self.project);
        if self
            .audio_cache
            .as_ref()
            .map(|(_, cached)| *cached == key)
            .unwrap_or(false)
        {
            self.audio_mix_due = None;
            return;
        }
        if self.audio_mixing {
            return;
        }
        self.audio_mix_due = Some(Instant::now() + AUDIO_MIX_DEBOUNCE);
    }

    /// Start the debounced mix once the project has been quiet long enough.
    fn tick_audio_mix(&mut self) {
        if self.audio_mixing {
            return;
        }
        let Some(due) = self.audio_mix_due else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        if !audio::has_audio(&self.project, &self.assets) {
            self.audio_mix_due = None;
            return;
        }
        let key = audio::mix_key(&self.project);
        if self
            .audio_cache
            .as_ref()
            .map(|(_, cached)| *cached == key)
            .unwrap_or(false)
        {
            self.audio_mix_due = None;
            return;
        }
        // Processing audio makes the audible timeline unavailable for a moment;
        // pause the picture and remember to resume once the cache is ready.
        if self.playing {
            self.stop_playback();
            self.resume_after_loading = true;
        }
        self.audio_mix_due = None;
        self.audio_mixing = true;
        let project = self.project.clone();
        let assets = self.assets.clone();
        let tx = self.ui_tx.clone();
        let sr = self.project.sample_rate;
        std::thread::spawn(move || {
            let path = crate::hw::temp_path("preview", "wav");
            let cancel = AtomicBool::new(false);
            let result = audio::render_audio(&project, &assets, sr, &path, &cancel, |_| {})
                .ok()
                .flatten();
            let _ = tx.send(UiMsg::AudioReady(key, result));
        });
    }

    /// Scroll the timeline so the playhead is on screen, leaving a margin.
    ///
    /// Returns true when the view moved. Used by the jump-to-ends controls,
    /// which can otherwise park the playhead outside the visible range.
    fn reveal_playhead(&mut self) -> bool {
        let width = f32_of(self.geometry.borrow().view.size.width);
        if width <= 1.0 {
            return false;
        }
        let visible = ((width - HEADER_W) / self.pps.max(1.0)).max(0.1);
        let Some(target) = reveal_scroll_target(self.playhead as f32, self.scroll, visible) else {
            return false;
        };
        let target = target.clamp(0.0, self.max_hscroll());
        if (target - self.scroll).abs() < 0.01 {
            return false;
        }
        self.scroll = target;
        true
    }

    /// Move the playhead and keep the timeline showing it.
    fn seek_to(&mut self, time: f64, cx: &mut Context<Self>) {
        self.stop_playback();
        let duration = self.project.duration().max(0.0);
        self.playhead = time.clamp(0.0, duration);
        self.reveal_playhead();
        self.request_preview(false);
        cx.notify();
    }

    fn step(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.seek_to(self.playhead + seconds, cx);
    }

    // ------------------------------------------------------------- interaction

    fn time_at(&self, x: Pixels) -> f64 {
        let geometry = self.geometry.borrow();
        // `view` is the whole lanes region (header column included), while the
        // ruler's zero sits after the track headers.
        let origin = f32_of(geometry.view.origin.x) + HEADER_W;
        let pps = self.pps.max(1.0);
        let t = self.scroll as f64 + ((f32_of(x) - origin) / pps) as f64;
        t.max(0.0)
    }

    fn save_layout(&self) {
        UiLayout {
            timeline_height: Some(self.timeline_height),
            meter_width: Some(self.meter_width),
            snap_enabled: Some(self.snap_enabled),
            gizmo_snap: Some(self.gizmo_snap),
            background: Some(self.default_background),
            background_alpha: Some(self.default_background_alpha),
            integration_prompted: self.integration_prompted,
        }
        .save();
    }

    fn timeline_view_width(&self) -> f32 {
        (f32_of(self.geometry.borrow().view.size.width) - HEADER_W).max(120.0)
    }

    fn max_hscroll(&self) -> f32 {
        let visible = self.timeline_view_width() / self.pps.max(1.0);
        ((self.project.duration() + 2.0) as f32 - visible).max(0.0)
    }

    fn track_at(&self, y: Pixels) -> Option<usize> {
        let geometry = self.geometry.borrow();
        let origin = f32_of(geometry.view.origin.y);
        let rel = f32_of(y) - origin + self.vscroll;
        if rel < 0.0 {
            return None;
        }
        let index = (rel / ROW_H) as usize;
        if index < self.project.tracks.len() {
            Some(index)
        } else {
            None
        }
    }

    /// Track a drop of `kind` media should land on for a pointer at `y`.
    ///
    /// Only matching tracks are valid: audio clips belong on audio tracks and
    /// video/still clips on video tracks. Hovering the wrong kind snaps to the
    /// nearest track that can actually hold the asset, so the drop indicator
    /// never promises a placement the drop itself would refuse.
    fn drop_track_at(&self, y: Pixels, kind: MediaKind) -> Option<usize> {
        let wanted = track_kind_for(kind);
        let hovered = self.track_at(y)?;
        if self.project.tracks.get(hovered)?.kind == wanted {
            return Some(hovered);
        }
        self.project
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| track.kind == wanted)
            .min_by_key(|(index, _)| (*index as i64 - hovered as i64).abs())
            .map(|(index, _)| index)
    }

    /// Vertical position of a window point inside the lane stack, in scroll
    /// space (as opposed to view space).
    fn lane_content_y(&self, y: f32) -> f32 {
        let origin = f32_of(self.geometry.borrow().view.origin.y);
        (y - origin + self.vscroll).max(0.0)
    }

    /// Scroll the timeline while the pointer is parked near an edge of the
    /// lanes.
    ///
    /// Long drags (a box selection, an asset dragged in from outside) have to
    /// be able to run past the viewport, otherwise the only way to reach media
    /// off screen would be to drop, scroll and try again. Returns true when the
    /// view moved, telling the caller to re-derive whatever came from the
    /// pointer position.
    fn auto_scroll_lanes(&mut self, x: f32, y: f32) -> bool {
        let geometry = *self.geometry.borrow();
        let width = f32_of(geometry.view.size.width);
        let height = f32_of(geometry.view.size.height);
        if width < 1.0 || height < 1.0 {
            return false;
        }
        let left = f32_of(geometry.view.origin.x) + HEADER_W;
        let right = f32_of(geometry.view.origin.x) + width;
        let top = f32_of(geometry.view.origin.y);
        let bottom = top + height;
        if x < left - AUTO_SCROLL_EDGE || x > right + AUTO_SCROLL_EDGE || y < top || y > bottom {
            return false;
        }
        let mut moved = false;
        // Horizontal: the closer to the edge, the faster it glides.
        let horizontal = if x < left + AUTO_SCROLL_EDGE {
            -((left + AUTO_SCROLL_EDGE - x) / AUTO_SCROLL_EDGE)
        } else if x > right - AUTO_SCROLL_EDGE {
            (x - (right - AUTO_SCROLL_EDGE)) / AUTO_SCROLL_EDGE
        } else {
            0.0
        };
        if horizontal.abs() > 0.01 {
            let step = horizontal.clamp(-1.0, 1.0) * AUTO_SCROLL_STEP / self.pps.max(1.0);
            let target = (self.scroll + step).clamp(0.0, self.max_hscroll());
            if (target - self.scroll).abs() > 0.0005 {
                self.scroll = target;
                moved = true;
            }
        }
        // Vertical: same idea for tall track stacks.
        let vertical = if y < top + AUTO_SCROLL_EDGE {
            -((top + AUTO_SCROLL_EDGE - y) / AUTO_SCROLL_EDGE)
        } else if y > bottom - AUTO_SCROLL_EDGE {
            (y - (bottom - AUTO_SCROLL_EDGE)) / AUTO_SCROLL_EDGE
        } else {
            0.0
        };
        if vertical.abs() > 0.01 {
            let content = self.project.tracks.len() as f32 * ROW_H + 48.0;
            let view = self.lanes_view_height();
            let target = (self.vscroll + vertical.clamp(-1.0, 1.0) * AUTO_SCROLL_STEP)
                .clamp(0.0, (content - view).max(0.0));
            if (target - self.vscroll).abs() > 0.5 {
                self.vscroll = target;
                moved = true;
            }
        }
        moved
    }

    /// Keep the playhead inside the visible part of the timeline.
    ///
    /// Playback pages forward instead of scrolling continuously: once the
    /// playhead reaches the right margin the view jumps so the playhead sits
    /// near the left edge again. Returns true when the view moved.
    fn follow_playhead(&mut self) -> bool {
        let width = f32_of(self.geometry.borrow().view.size.width);
        if width < 1.0 {
            return false;
        }
        let visible = ((width - HEADER_W) / self.pps.max(1.0)).max(0.1);
        let playhead = self.playhead as f32;
        let margin = (visible * 0.08).clamp(0.05, 1.5);
        let scroll = self.scroll;
        let target = if playhead > scroll + visible - margin {
            playhead - visible * 0.15
        } else if playhead < scroll {
            (playhead - margin).max(0.0)
        } else {
            return false;
        };
        let target = target.clamp(0.0, self.max_hscroll());
        if (target - self.scroll).abs() < 0.01 {
            return false;
        }
        self.scroll = target;
        true
    }

    /// Drive auto-scroll for whatever drag is currently in flight.
    ///
    /// Called from the UI poll so a pointer parked at the edge keeps scrolling
    /// even when it stops moving (drag/mouse-move events only arrive on
    /// movement).
    fn tick_auto_scroll(&mut self) -> bool {
        if let Some(mut marquee) = self.marquee {
            if !marquee.moved || !self.auto_scroll_lanes(marquee.pointer.0, marquee.pointer.1) {
                return false;
            }
            // The content moved under the pointer, so re-anchor the moving
            // corner to where the pointer now sits.
            marquee.current = (
                self.time_at(px(marquee.pointer.0)).max(0.0),
                self.lane_content_y(marquee.pointer.1),
            );
            self.marquee = Some(marquee);
            self.apply_marquee_selection();
            return true;
        }
        if let Some(mut drop) = self.drop_preview.clone() {
            if !self.auto_scroll_lanes(drop.x, drop.y) {
                return false;
            }
            if let Some(track) = self.drop_track_at(px(drop.y), drop.kind) {
                drop.track = track;
            }
            drop.time = self.time_at(px(drop.x)).max(0.0);
            self.drop_preview = Some(drop);
            return true;
        }
        false
    }

    fn timeline_lanes_height(&self) -> f32 {
        (self.timeline_height - TIMELINE_CHROME_H).max(60.0)
    }

    /// The real lanes viewport height, falling back to the configured panel
    /// height before the first layout pass. Scrollbar geometry must use this
    /// value or the thumb drifts when the window is resized.
    fn lanes_view_height(&self) -> f32 {
        let measured = f32_of(self.geometry.borrow().view.size.height);
        if measured > 1.0 {
            measured
        } else {
            self.timeline_lanes_height()
        }
    }

    fn begin_drag(
        &mut self,
        event: &MouseDownEvent,
        clip: Option<ClipId>,
        kind: DragKind,
        cx: &mut Context<Self>,
    ) {
        let info = clip
            .and_then(|id| self.project.clip(id))
            .map(|(track, c)| (c.start, c.end(), track.id));
        let Some((start, end, track)) = info else {
            self.drag = Some(DragState {
                kind,
                clip: None,
                track: None,
                grab: 0.0,
                orig_start: 0.0,
                orig_end: 0.0,
            });
            if kind == DragKind::Scrub {
                // Scrubbing without a clip must still refresh the preview.
                self.request_preview(true);
            }
            cx.notify();
            return;
        };
        if kind != DragKind::Scrub {
            self.stop_playback();
        }
        self.drag_undo = false;
        let time = self.time_at(event.position.x);
        self.drag = Some(DragState {
            kind,
            clip,
            track: Some(track),
            grab: time - start,
            orig_start: start,
            orig_end: end,
        });
        if kind == DragKind::Scrub {
            self.stop_playback();
            self.playhead = time.clamp(0.0, self.project.duration());
            self.request_preview(true);
        }
        cx.notify();
    }

    fn update_marquee(&mut self, event: &MouseMoveEvent) {
        let Some(mut marquee) = self.marquee else {
            return;
        };
        let pointer = (f32_of(event.position.x), f32_of(event.position.y));
        if (pointer.0 - marquee.pressed_at.0).abs() > 3.0
            || (pointer.1 - marquee.pressed_at.1).abs() > 3.0
        {
            marquee.moved = true;
        }
        // Track the pointer in content space so the box stays glued to the
        // media it started on while the timeline scrolls under it.
        marquee.pointer = pointer;
        marquee.current = (
            self.time_at(event.position.x).max(0.0),
            self.lane_content_y(pointer.1),
        );
        self.marquee = Some(marquee);
        self.apply_marquee_selection();
    }

    /// Recompute the clip selection covered by the current marquee box.
    fn apply_marquee_selection(&mut self) {
        let Some(marquee) = self.marquee else {
            return;
        };
        if !marquee.moved {
            return;
        }
        let t0 = marquee.start.0.min(marquee.current.0);
        let t1 = marquee.start.0.max(marquee.current.0);
        if t1 <= t0 {
            return;
        }
        let y0 = marquee.start.1.min(marquee.current.1);
        let y1 = marquee.start.1.max(marquee.current.1);
        let first_row = (y0.max(0.0) / ROW_H).floor() as usize;
        let last_row = (y1.max(0.0) / ROW_H).floor() as usize;
        let mut ids = if marquee.additive {
            self.selection.clone()
        } else {
            Vec::new()
        };
        if marquee.keys {
            let mut keys = if marquee.additive {
                self.selected_keys.clone()
            } else {
                Vec::new()
            };
            for (index, track) in self.project.tracks.iter().enumerate() {
                if index < first_row || index > last_row {
                    continue;
                }
                for clip in &track.clips {
                    for (key_index, key) in clip.keys.iter().enumerate() {
                        let at = clip.start + key.t;
                        if at >= t0 && at <= t1 && !keys.contains(&(clip.id, key_index)) {
                            keys.push((clip.id, key_index));
                        }
                    }
                }
            }
            self.selected_keys = keys;
            return;
        }
        for (index, track) in self.project.tracks.iter().enumerate() {
            if track.locked || index < first_row || index > last_row {
                continue;
            }
            for clip in &track.clips {
                if clip.end() > t0 && clip.start < t1 && !ids.contains(&clip.id) {
                    ids.push(clip.id);
                }
            }
        }
        self.selection = ids;
    }

    // ------------------------------------------------------ keyframe editing

    fn select_key_at(&mut self, clip_id: ClipId, index: usize, additive: bool) {
        let entry = (clip_id, index);
        if additive {
            if let Some(position) = self.selected_keys.iter().position(|item| *item == entry) {
                self.selected_keys.remove(position);
            } else {
                self.selected_keys.push(entry);
            }
        } else if !self.selected_keys.contains(&entry) {
            self.selected_keys.clear();
            self.selected_keys.push(entry);
        }
        self.key_menu = None;
    }

    fn begin_key_drag(
        &mut self,
        clip_id: ClipId,
        index: usize,
        grab_time: f64,
        additive: bool,
        cx: &mut Context<Self>,
    ) {
        self.select_key_at(clip_id, index, additive);
        let mut originals: Vec<(ClipId, Vec<TransformKey>)> = Vec::new();
        for (owner, _) in &self.selected_keys {
            if originals.iter().any(|(id, _)| id == owner) {
                continue;
            }
            if let Some((_, clip)) = self.project.clip(*owner) {
                originals.push((*owner, clip.keys.clone()));
            }
        }
        if originals.is_empty() {
            return;
        }
        self.key_drag = Some(KeyDrag {
            grab_time,
            originals,
            selected: self.selected_keys.clone(),
            moved: false,
            undo_pushed: false,
        });
        cx.stop_propagation();
        cx.notify();
    }

    fn update_key_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(mut drag) = self.key_drag.clone() else {
            return;
        };
        if !drag.undo_pushed {
            self.push_undo();
            drag.undo_pushed = true;
        }
        let delta = self.time_at(event.position.x) - drag.grab_time;
        for (clip_id, original) in &drag.originals {
            let duration = self
                .project
                .clip(*clip_id)
                .map(|(_, clip)| clip.duration)
                .unwrap_or(0.0);
            let mut keys = original.clone();
            for (owner, index) in &drag.selected {
                if owner != clip_id {
                    continue;
                }
                if let Some(key) = keys.get_mut(*index) {
                    key.t = (key.t + delta).clamp(0.0, duration.max(0.0));
                    // Moving a synced key turns it into a local override so it
                    // keeps its new spot instead of being regenerated.
                    key.synced = false;
                }
            }
            self.project.set_keys_raw(*clip_id, keys, false);
        }
        drag.moved = true;
        self.key_drag = Some(drag);
        self.last_preview_key = None;
        self.request_preview(true);
        cx.notify();
    }

    fn finish_key_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.key_drag.take() else {
            return;
        };
        // Remember where each selected key ended up, then sort each clip and
        // remap the selection indices to the new order.
        let mut times: Vec<(ClipId, f64)> = Vec::new();
        for (clip_id, index) in &drag.selected {
            if let Some((_, clip)) = self.project.clip(*clip_id)
                && let Some(key) = clip.keys.get(*index)
            {
                times.push((*clip_id, key.t));
            }
        }
        let mut sorted_clips: Vec<ClipId> = Vec::new();
        for (clip_id, _) in &drag.originals {
            if sorted_clips.contains(clip_id) {
                continue;
            }
            sorted_clips.push(*clip_id);
            if let Some((_, clip)) = self.project.clip(*clip_id) {
                let keys = clip.keys.clone();
                self.project.set_keys_raw(*clip_id, keys, true);
            }
        }
        self.selected_keys = times
            .into_iter()
            .filter_map(|(clip_id, t)| {
                self.project.clip(clip_id).and_then(|(_, clip)| {
                    clip.keys
                        .iter()
                        .position(|key| (key.t - t).abs() < 1e-6)
                        .map(|index| (clip_id, index))
                })
            })
            .collect();
        if drag.moved && drag.undo_pushed {
            self.mark_dirty(cx, true);
        }
        self.request_preview(false);
        cx.notify();
    }

    /// All selected keys as (clip, absolute timeline time, key). When nothing
    /// is selected, falls back to every key on the primary clip.
    fn key_selection_items(&self) -> Vec<(ClipId, f64, TransformKey)> {
        let mut items = Vec::new();
        if self.selected_keys.is_empty() {
            if let Some(clip_id) = self.primary_selection()
                && let Some((_, clip)) = self.project.clip(clip_id)
            {
                for key in &clip.keys {
                    items.push((clip_id, clip.start + key.t, key.clone()));
                }
            }
            return items;
        }
        for (clip_id, index) in &self.selected_keys {
            if let Some((_, clip)) = self.project.clip(*clip_id)
                && let Some(key) = clip.keys.get(*index)
            {
                items.push((*clip_id, clip.start + key.t, key.clone()));
            }
        }
        items
    }

    fn copy_selected_keys(&mut self, cx: &mut Context<Self>) {
        let items = self.key_selection_items();
        if items.is_empty() {
            self.status = "No keyframes to copy".to_string();
            cx.notify();
            return;
        }
        let base = items
            .iter()
            .map(|(_, at, _)| *at)
            .fold(f64::INFINITY, f64::min);
        self.key_clipboard = items
            .into_iter()
            .map(|(_, at, key)| {
                let offset = at - base;
                (offset, key)
            })
            .collect();
        let count = self.key_clipboard.len();
        self.status = format!("Copied {count} keyframe(s)");
        cx.notify();
    }

    fn paste_keys(&mut self, cx: &mut Context<Self>) {
        if self.key_clipboard.is_empty() {
            self.status = "No keyframes copied".to_string();
            cx.notify();
            return;
        }
        let targets: Vec<ClipId> = if self.selection.is_empty() {
            self.primary_selection().into_iter().collect()
        } else {
            self.selection.clone()
        };
        if targets.is_empty() {
            self.status = "Select a clip to paste keyframes onto".to_string();
            cx.notify();
            return;
        }
        self.push_undo();
        let clipboard = self.key_clipboard.clone();
        let mut pasted = 0usize;
        for target in targets {
            let Some((_, clip)) = self.project.clip(target) else {
                continue;
            };
            let start_at = (self.playhead - clip.start).max(0.0);
            let duration = clip.duration.max(0.0);
            let mut keys = clip.keys.clone();
            for (offset, template) in &clipboard {
                let t = (start_at + offset).clamp(0.0, duration);
                let mut key = template.clone();
                key.t = t;
                key.synced = false;
                if let Some(existing) = keys
                    .iter_mut()
                    .find(|existing| (existing.t - t).abs() < 0.02)
                {
                    *existing = key;
                } else {
                    keys.push(key);
                }
                pasted += 1;
            }
            self.project.set_keys_raw(target, keys, true);
        }
        self.status = format!("Pasted {pasted} keyframe(s)");
        self.mark_dirty(cx, true);
    }

    fn delete_selected_keys(&mut self, cx: &mut Context<Self>) -> bool {
        if self.selected_keys.is_empty() {
            return false;
        }
        let selected = self.selected_keys.clone();
        self.push_undo();
        let mut groups: Vec<(ClipId, Vec<usize>)> = Vec::new();
        for (clip_id, index) in selected {
            if let Some(group) = groups.iter_mut().find(|(id, _)| *id == clip_id) {
                group.1.push(index);
            } else {
                groups.push((clip_id, vec![index]));
            }
        }
        for (clip_id, mut indices) in groups {
            indices.sort_unstable();
            indices.dedup();
            let Some((_, clip)) = self.project.clip(clip_id) else {
                continue;
            };
            let mut keys = clip.keys.clone();
            for index in indices.into_iter().rev() {
                if index < keys.len() {
                    keys.remove(index);
                }
            }
            self.project.set_keys_raw(clip_id, keys, true);
        }
        self.selected_keys.clear();
        self.mark_dirty(cx, true);
        true
    }

    // --------------------------------------------------------- motion tools

    /// The inspector tool currently selected. Drawing modes win over the
    /// panel tab because they are transient and may be auto-disarmed.
    fn active_inspector_tool(&self) -> InspectorTool {
        if self.blur_draw_mode {
            InspectorTool::Blur
        } else if self.stick_pick {
            InspectorTool::Pin
        } else if self.motion_draw_mode {
            InspectorTool::Motion
        } else {
            match self.inspector_tab {
                InspectorTab::Properties => InspectorTool::Select,
                InspectorTab::Keyframes => InspectorTool::Keys,
                InspectorTab::Chroma => InspectorTool::Chroma,
                InspectorTab::Motion => InspectorTool::Motion,
                InspectorTab::Blur => InspectorTool::Blur,
            }
        }
    }

    /// Switch the inspector to a tool. Drawing tools also arm their camera
    /// mode so the panel and the viewport never disagree about what is active.
    fn set_inspector_tool(&mut self, tool: InspectorTool, cx: &mut Context<Self>) {
        self.stop_playback();
        self.blur_draw_mode = false;
        self.motion_draw_mode = false;
        self.stick_pick = false;
        self.motion_drag = None;
        self.inspector_dropdown = None;
        self.inspector_scroll.set_offset(point(px(0.), px(0.)));
        match tool {
            InspectorTool::Select => {
                self.inspector_tab = InspectorTab::Properties;
                self.status = "Select tool".to_string();
            }
            InspectorTool::Keys => {
                self.inspector_tab = InspectorTab::Keyframes;
                self.status = "Keyframe controls".to_string();
            }
            InspectorTool::Chroma => {
                self.inspector_tab = InspectorTab::Chroma;
                self.status = "Chroma key controls".to_string();
            }
            InspectorTool::Motion => {
                self.inspector_tab = InspectorTab::Motion;
                self.motion_draw_mode = true;
                self.status =
                    "Motion tool — drag on the camera to mark the area to follow".to_string();
            }
            InspectorTool::Pin => {
                self.inspector_tab = InspectorTab::Motion;
                self.stick_pick = true;
                self.status = "Pin tool — click the camera to place the stick point".to_string();
            }
            InspectorTool::Blur => {
                self.inspector_tab = InspectorTab::Blur;
                self.blur_draw_mode = true;
                self.status = "Blur tool — drag on the camera to draw a mask".to_string();
            }
        }
        cx.notify();
    }

    fn begin_motion_drag(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(clip_id) = self.primary_selection() else {
            return;
        };
        let Some(point) = self.blur_project_point(event.position) else {
            return;
        };
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        let at = self.displayed_frame_time();
        let sample = self.project.transform_for(clip, at);
        let point =
            project_to_source_point(clip, sample, self.project.width, self.project.height, point);
        let point = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        if self.stick_pick {
            self.stick_point = Some(point);
            self.stick_pick = false;
            self.status = format!(
                "Stick point set at {:.0}%, {:.0}%",
                point.0 * 100.0,
                point.1 * 100.0
            );
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if !self.motion_draw_mode {
            return;
        }
        self.motion_drag = Some(MotionDrag {
            start: point,
            current: point,
        });
        self.inspector_dropdown = None;
        cx.stop_propagation();
        cx.notify();
    }

    fn update_motion_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(mut drag) = self.motion_drag else {
            return;
        };
        let Some(point) = self.blur_project_point(event.position) else {
            return;
        };
        let Some(clip_id) = self.primary_selection() else {
            return;
        };
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        let at = self.displayed_frame_time();
        let sample = self.project.transform_for(clip, at);
        let point =
            project_to_source_point(clip, sample, self.project.width, self.project.height, point);
        drag.current = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        self.motion_drag = Some(drag);
        cx.notify();
    }

    fn finish_motion_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.motion_drag.take() else {
            return;
        };
        let Some(clip_id) = self.primary_selection() else {
            return;
        };
        let x = drag.start.0.min(drag.current.0);
        let y = drag.start.1.min(drag.current.1);
        let w = (drag.start.0 - drag.current.0)
            .abs()
            .max(8.0 / self.project.width.max(1) as f32);
        let h = (drag.start.1 - drag.current.1)
            .abs()
            .max(8.0 / self.project.height.max(1) as f32);
        let region = MotionRegion { x, y, w, h }.clamped();
        let ease = self
            .project
            .clip(clip_id)
            .and_then(|(_, clip)| clip.motion.as_ref())
            .map(|motion| motion.ease)
            .unwrap_or_default();
        self.push_undo();
        self.project.set_motion_track(
            clip_id,
            Some(MotionTrack {
                region,
                fps: 0.0,
                source_start: 0.0,
                loop_source: 0.0,
                speed: 1.0,
                ease,
                samples: Vec::new(),
            }),
        );
        self.motion_draw_mode = false;
        self.status = "Motion area drawn — press Track motion to follow it".to_string();
        self.mark_dirty(cx, true);
    }

    /// Re-run tracking after an edit when this clip already had measured
    /// motion. The samples stay visible until the new result replaces them.
    fn retrack_motion_if_calculated(&mut self, clip_id: ClipId, cx: &mut Context<Self>) {
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        if clip.kind != MediaKind::Video
            || !clip.motion.as_ref().is_some_and(|m| !m.samples.is_empty())
            || self.motion_tracking.contains_key(&clip_id)
        {
            return;
        }
        self.start_motion_tracking(clip_id, cx);
    }

    fn start_motion_tracking(&mut self, clip_id: ClipId, cx: &mut Context<Self>) {
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        let region = clip.motion.as_ref().map(|m| m.region).unwrap_or_default();
        let path = clip.path.clone();
        let speed = clip.speed();
        let source_in = clip.source_in;
        // A looping clip only needs one cycle tracked: the samples are anchored
        // to source time, so they repeat for however long the clip runs on the
        // timeline (including after it is extended).
        let looping = clip.repeat && clip.source_duration > 0.001;
        let loop_source = if looping { clip.source_duration } else { 0.0 };
        let (source_start, duration) = if looping {
            (0.0, clip.source_duration / speed as f64)
        } else {
            let mut duration = clip.duration;
            if clip.source_duration > 0.001 {
                duration =
                    duration.min(((clip.source_duration - source_in).max(0.01)) / speed as f64);
            }
            (source_in, duration)
        };
        if duration <= 0.01 {
            self.status = "Clip is too short to track".to_string();
            cx.notify();
            return;
        }
        self.motion_token = self.motion_token.wrapping_add(1);
        let token = self.motion_token;
        // Replacing a running job is allowed; its late result is discarded by
        // the token check in the MotionReady handler.
        self.motion_tracking.insert(clip_id, token);
        self.status = if looping {
            "Tracking one loop — it will repeat for the whole clip…".to_string()
        } else {
            "Tracking motion…".to_string()
        };
        self.last_spin = Instant::now();
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let result =
                tracking::track_region(&path, source_start, duration, loop_source, speed, region)
                    .map_err(|err| format!("{err:#}"));
            let _ = tx.send(UiMsg::MotionReady(clip_id, path, token, result));
        });
        cx.notify();
    }

    fn stick_selected_to_target(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.stick_target else {
            self.status = "Set a stick target clip first".to_string();
            cx.notify();
            return;
        };
        let point = self
            .stick_point
            .or_else(|| {
                self.project
                    .motion_track(target)
                    .map(|motion| motion.region.centre())
            })
            .unwrap_or((0.5, 0.5));
        let children: Vec<ClipId> = self
            .selection
            .iter()
            .copied()
            .filter(|id| *id != target)
            .collect();
        if children.is_empty() {
            self.status = "Select the clip(s) to stick, then pin them".to_string();
            cx.notify();
            return;
        }
        self.push_undo();
        let mut count = 0;
        for child in children {
            if self.project.stick_clip(child, target, point, self.playhead) {
                count += 1;
            }
        }
        self.status = format!("Stuck {count} clip(s) to the target point");
        self.mark_dirty(cx, true);
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, window: &Window, cx: &mut Context<Self>) {
        if self.key_drag.is_some() {
            if event.pressed_button.is_some() {
                self.update_key_drag(event, cx);
            } else {
                self.finish_key_drag(cx);
            }
            return;
        }
        if self.motion_drag.is_some() {
            if event.pressed_button.is_some() {
                self.update_motion_drag(event, cx);
            } else {
                self.finish_motion_drag(cx);
            }
            return;
        }
        if self.marquee.is_some() {
            self.update_marquee(event);
            cx.notify();
            return;
        }
        if self.color_eyedropper {
            let color = self.sample_preview_rgb(event.position);
            if self.picker_hover_color != color || self.picker_hover_pos != Some(event.position) {
                self.picker_hover_color = color;
                self.picker_hover_pos = Some(event.position);
                cx.notify();
            }
            return;
        }
        if let Some(index) = self.color_drag {
            if event.pressed_button.is_some() {
                let bounds = self.color_slider_bounds.borrow()[index];
                let width = f32::from(bounds.size.width);
                if width > 0.5 {
                    let fraction = ((f32::from(event.position.x) - f32::from(bounds.origin.x))
                        / width)
                        .clamp(0.0, 1.0);
                    self.set_picker_component(index, fraction, cx);
                }
            } else {
                self.color_drag = None;
            }
            cx.notify();
            return;
        }
        // Middle-button pans must stop as soon as the button is no longer held,
        // even when the matching mouse-up was delivered outside the timeline.
        if event.pressed_button.is_none()
            && (self.timeline_pan.take().is_some() | self.preview_pan_drag.take().is_some())
        {
            cx.notify();
        }
        if let Some((start_y, start_offset)) = self.inspector_drag {
            let y = f32_of(event.position.y);
            let view_h = f32_of(self.inspector_scroll.bounds().size.height);
            let max_offset = f32_of(self.inspector_scroll.max_offset().y);
            if view_h > 20.0 && max_offset > 0.5 {
                let thumb_h = (view_h * view_h / (view_h + max_offset)).clamp(24.0, view_h);
                let travel = (view_h - thumb_h).max(1.0);
                let offset =
                    (start_offset + (y - start_y) * (max_offset / travel)).clamp(0.0, max_offset);
                self.inspector_scroll.set_offset(point(px(0.), px(offset)));
            }
            cx.notify();
            return;
        }
        if let Some((start_x, start_width)) = self.meter_drag {
            let x = f32_of(event.position.x);
            self.meter_width = (start_width - (x - start_x)).clamp(96.0, 360.0);
            cx.notify();
            return;
        }
        if let Some((last_x, last_y)) = self.preview_pan_drag {
            let x = f32_of(event.position.x);
            let y = f32_of(event.position.y);
            self.preview_pan.0 += x - last_x;
            self.preview_pan.1 += y - last_y;
            self.preview_pan_drag = Some((x, y));
            cx.notify();
            return;
        }
        if let Some((last_x, last_y)) = self.timeline_pan {
            let x = f32_of(event.position.x);
            let y = f32_of(event.position.y);
            self.scroll =
                (self.scroll - (x - last_x) / self.pps.max(1.0)).clamp(0.0, self.max_hscroll());
            let content = self.project.tracks.len() as f32 * ROW_H + 48.0;
            let view = self.lanes_view_height();
            self.vscroll = (self.vscroll - (y - last_y)).clamp(0.0, (content - view).max(0.0));
            self.timeline_pan = Some((x, y));
            cx.notify();
            return;
        }
        if let Some(last_x) = self.hscroll_drag {
            let x = f32_of(event.position.x);
            let dx = x - last_x;
            let view_w = self.timeline_view_width();
            let track_w = (view_w - 9.0).max(1.0);
            let pps = self.pps.max(1.0);
            let duration = self.project.duration().max(0.0) as f32 + 2.0;
            // One pixel of thumb travel covers `content_w / track_w` pixels of
            // the timeline, not just 1/pps seconds.
            let content_w = (duration * pps).max(view_w);
            let secs_per_track_px = content_w / track_w / pps;
            self.scroll = (self.scroll + dx * secs_per_track_px).clamp(0.0, self.max_hscroll());
            self.hscroll_drag = Some(x);
            cx.notify();
            return;
        }
        if let Some(grab) = self.vscroll_drag {
            let view_bounds = *self.geometry.borrow();
            let view_h = self.lanes_view_height();
            let content = self.project.tracks.len() as f32 * ROW_H + 48.0;
            let thumb_h = (view_h / content * view_h).clamp(26.0, view_h);
            let travel = (view_h - thumb_h).max(1.0);
            let rel = f32_of(event.position.y) - f32_of(view_bounds.view.origin.y) - grab;
            let max_scroll = (content - view_h).max(0.0);
            self.vscroll = (rel / travel * max_scroll).clamp(0.0, max_scroll);
            cx.notify();
            return;
        }
        if self.splitter_drag {
            let viewport = window.viewport_size();
            let vh = f32::from(viewport.height);
            let target = vh - f32::from(event.position.y) - 24.0;
            self.timeline_height = target.clamp(200.0, (vh - 300.0).max(200.0));
            cx.notify();
            return;
        }
        if self.blur_drag.is_some() {
            self.update_blur_drag(event, cx);
            return;
        }
        if self.gizmo_drag.is_some() {
            self.update_gizmo_drag(event, cx);
            return;
        }
        let Some(drag) = self.drag else {
            return;
        };
        let time = self.time_at(event.position.x);
        if drag.kind != DragKind::Scrub && !self.drag_undo {
            self.push_undo();
            self.drag_undo = true;
        }
        match drag.kind {
            DragKind::Scrub => {
                self.playhead = time.clamp(0.0, self.project.duration().max(0.0));
                self.request_preview(true);
            }
            DragKind::Move => {
                if let Some(clip) = drag.clip {
                    let raw_start = (time - drag.grab).max(0.0);
                    let new_start = self.snap_time(raw_start, Some(clip));
                    if let Some(index) = self.track_at(event.position.y) {
                        let target = self.project.tracks[index].id;
                        self.project.place_clip(clip, target, new_start);
                    } else if let Some(track) = drag.track {
                        self.project.place_clip(clip, track, new_start);
                    }
                    self.request_preview(true);
                }
            }
            DragKind::TrimLeft => {
                if let Some(clip) = drag.clip {
                    let snapped = self.snap_time(time, Some(clip));
                    self.project.trim_clip(clip, snapped, drag.orig_end);
                    self.request_preview(true);
                }
            }
            DragKind::TrimRight => {
                if let Some(clip) = drag.clip {
                    let snapped = self.snap_time(time, Some(clip));
                    self.project.trim_clip(clip, drag.orig_start, snapped);
                    self.request_preview(true);
                }
            }
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.key_drag.is_some() {
            self.finish_key_drag(cx);
            return;
        }
        if self.motion_drag.is_some() {
            self.finish_motion_drag(cx);
            return;
        }
        if let Some(marquee) = self.marquee.take() {
            if !marquee.moved {
                self.playhead = marquee
                    .start_time
                    .clamp(0.0, self.project.duration().max(0.0));
                self.request_preview(false);
            }
            cx.notify();
            return;
        }
        if self.color_drag.take().is_some() {
            cx.notify();
            return;
        }
        if self.inspector_drag.take().is_some() {
            cx.notify();
            return;
        }
        if self.meter_drag.take().is_some() {
            self.save_layout();
            cx.notify();
            return;
        }
        if self.preview_pan_drag.take().is_some() {
            cx.notify();
            return;
        }
        if self.timeline_pan.take().is_some() {
            cx.notify();
            return;
        }
        if self.vscroll_drag.take().is_some() {
            cx.notify();
            return;
        }
        if self.hscroll_drag.take().is_some() {
            cx.notify();
            return;
        }
        if self.splitter_drag {
            self.splitter_drag = false;
            self.save_layout();
            cx.notify();
            return;
        }
        if self.blur_drag.is_some() {
            self.finish_blur_drag(cx);
            return;
        }
        if self.gizmo_drag.is_some() {
            self.finish_gizmo_drag(cx);
            return;
        }
        if let Some(drag) = self.drag.take() {
            if drag.kind == DragKind::Scrub {
                // Sharpen the frame once the user stops scrubbing.
                self.request_preview(false);
            } else if self.drag_undo {
                // Only commit when the drag actually changed something.
                self.mark_dirty(cx, true);
            }
            cx.notify();
        }
    }

    fn primary_selection(&self) -> Option<ClipId> {
        self.selection.last().copied()
    }

    fn is_selected(&self, clip_id: ClipId) -> bool {
        self.selection.contains(&clip_id)
    }

    fn select_only(&mut self, clip_id: ClipId) {
        self.selection.clear();
        self.selection.push(clip_id);
        self.selected_keys.clear();
        self.inspector_dropdown = None;
    }

    fn toggle_selected(&mut self, clip_id: ClipId) {
        self.selected_keys.clear();
        if let Some(index) = self.selection.iter().position(|id| *id == clip_id) {
            self.selection.remove(index);
        } else {
            self.selection.push(clip_id);
        }
        self.inspector_dropdown = None;
    }

    fn prune_selection(&mut self) {
        self.selection
            .retain(|clip_id| self.project.clip(*clip_id).is_some());
    }

    fn split(&mut self, cx: &mut Context<Self>) {
        let at = self.playhead;
        let will_split = self
            .project
            .tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .any(|clip| at > clip.start + 0.001 && at < clip.end() - 0.001);
        if !will_split {
            self.status = "Nothing to split at the playhead".to_string();
            cx.notify();
            return;
        }
        self.push_undo();
        if let Some(selected) = self.primary_selection() {
            let inside = self
                .project
                .clip(selected)
                .map(|(_, clip)| clip.contains(at))
                .unwrap_or(false);
            if inside {
                self.project.split_clip(selected, at);
                self.status = "Split clip".to_string();
                self.mark_dirty(cx, true);
                return;
            }
        }
        let new_ids = self.project.split_at(at);
        self.status = format!("Split {} clip(s)", new_ids.len());
        self.mark_dirty(cx, true);
        cx.notify();
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if self.delete_selected_keys(cx) {
            return;
        }
        let ids = self.selection.clone();
        if ids.is_empty() {
            return;
        }
        let existing: Vec<ClipId> = ids
            .into_iter()
            .filter(|id| self.project.clip(*id).is_some())
            .collect();
        if existing.is_empty() {
            self.selection.clear();
            cx.notify();
            return;
        }
        self.push_undo();
        let mut deleted = 0usize;
        for clip_id in existing {
            if self.project.delete_clip(clip_id) {
                deleted += 1;
            }
        }
        self.selection.clear();
        self.release_unused_media();
        self.status = if deleted == 1 {
            "Deleted clip".to_string()
        } else {
            format!("Deleted {deleted} clips")
        };
        self.mark_dirty(cx, true);
    }

    fn cycle_fit(&mut self, cx: &mut Context<Self>) {
        if let Some(selected) = self.primary_selection() {
            self.push_undo();
            self.project.cycle_fit(selected);
            self.mark_dirty(cx, true);
        }
    }

    fn zoom(&mut self, factor: f32, cx: &mut Context<Self>) {
        let old = self.pps.max(1.0);
        let anchor_time = self.scroll + 300.0 / old;
        self.pps = (self.pps * factor).clamp(12.0, 800.0);
        self.scroll = (anchor_time - 300.0 / self.pps)
            .clamp(0.0, (self.project.duration() as f32 + 10.0).max(0.0));
        if (old - self.pps).abs() > 0.01 {
            cx.notify();
        }
    }

    // -------------------------------------------------------------- project io

    fn dialog_import(&mut self) {
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let files = rfd::FileDialog::new()
                .set_title("Import media")
                .add_filter(
                    "Media",
                    &[
                        "mp4", "mov", "mkv", "webm", "avi", "m4v", "ts", "mp3", "wav", "flac",
                        "m4a", "aac", "ogg", "opus", "png", "jpg", "jpeg", "bmp", "tif", "tiff",
                        "webp",
                    ],
                )
                .pick_files()
                .unwrap_or_default();
            let _ = tx.send(UiMsg::ImportPicked(files));
        });
    }

    /// Ask for a file to use as the source of `clip_id`. The dialog is filtered
    /// to the family the clip lives in, so a visual clip cannot be pointed at an
    /// audio file (or vice versa) by accident.
    fn dialog_replace_media(&mut self, clip_id: ClipId) {
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        let audio = clip.kind == MediaKind::Audio;
        let old_path = clip.path.clone();
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(if audio {
                "Replace audio"
            } else {
                "Replace media"
            });
            if let Some(parent) = old_path.parent() {
                dialog = dialog.set_directory(parent);
            }
            dialog = if audio {
                dialog.add_filter(
                    "Audio",
                    &["mp3", "wav", "flac", "m4a", "aac", "ogg", "opus"],
                )
            } else {
                dialog.add_filter(
                    "Visual media",
                    &[
                        "mp4", "mov", "mkv", "webm", "avi", "m4v", "ts", "png", "jpg", "jpeg",
                        "bmp", "tif", "tiff", "webp",
                    ],
                )
            };
            let file = dialog.pick_file();
            let _ = tx.send(UiMsg::ReplacePicked(clip_id, file));
        });
    }

    /// Probe the new file off the UI thread, then hand the result back to
    /// `finish_media_replacement`.
    fn begin_media_replacement(&mut self, clip_id: ClipId, path: PathBuf) {
        let Some((_, clip)) = self.project.clip(clip_id) else {
            return;
        };
        if clip.path == path && !self.missing_assets.contains(&path) {
            self.status = "That file is already this clip's source".to_string();
            return;
        }
        let old_path = clip.path.clone();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        self.status = format!("Probing {name}…");
        let assets = self.assets.clone();
        let tx = self.ui_tx.clone();
        let hw_args = self.decode_args();
        std::thread::spawn(move || match assets.probe_asset(&path) {
            Ok(asset) => {
                let _ = tx.send(UiMsg::ReplaceReady(clip_id, old_path, asset.clone()));
                assets.cache_art(&path, hw_args.as_deref());
                let _ = tx.send(UiMsg::AssetCached(path));
            }
            Err(err) => {
                let _ = tx.send(UiMsg::ReplaceFailed(path, format!("{err:#}")));
            }
        });
    }

    /// Swap one clip's source after the replacement file has been probed. The
    /// clip keeps its trim, speed, keyframes, effects and every other property;
    /// only the file identity and probed source facts are adopted.
    fn finish_media_replacement(
        &mut self,
        clip_id: ClipId,
        old_path: PathBuf,
        asset: Arc<crate::assets::Asset>,
        cx: &mut Context<Self>,
    ) {
        let (matches, compatible) = match self.project.clip(clip_id) {
            Some((_, clip)) => (
                clip.path == old_path,
                clip.kind.accepts_replacement(asset.media.kind),
            ),
            None => return,
        };
        if !matches {
            // The clip was retargeted or removed while the dialog was open.
            return;
        }
        if !compatible {
            self.error = Some(format!(
                "{} is not a compatible replacement for this clip",
                asset.media.name
            ));
            self.status = "Media replacement failed".to_string();
            self.release_unused_media();
            cx.notify();
            return;
        }

        let new_name = asset.media.name.clone();
        // A tracked region survives a source swap, but its samples belong to
        // the old frames. Remember it so the new source can be tracked again
        // automatically instead of leaving stale motion data behind.
        let tracked_motion = self.project.clip(clip_id).and_then(|(_, clip)| {
            clip.motion
                .as_ref()
                .filter(|motion| !motion.samples.is_empty())
                .map(|motion| (motion.region, motion.ease))
        });
        let can_retrack = asset.media.has_video
            && asset.media.kind == MediaKind::Video
            && asset.media.duration > 0.01;
        self.push_undo();
        if self.project.replace_clip_media(clip_id, &asset.media) {
            if let Some((region, ease)) = tracked_motion {
                self.project.set_motion_track(
                    clip_id,
                    Some(MotionTrack {
                        region,
                        fps: 0.0,
                        source_start: 0.0,
                        loop_source: 0.0,
                        speed: 1.0,
                        ease,
                        samples: Vec::new(),
                    }),
                );
            }
            self.sync_thumb_for(&asset.media.path, &asset);
            self.missing_assets.remove(&asset.media.path);
            self.refresh_missing_assets();
            self.release_unused_media();
            self.error = None;
            self.status = format!("Replaced media with {new_name}");
            self.mark_dirty(cx, true);
            if tracked_motion.is_some() && can_retrack {
                self.start_motion_tracking(clip_id, cx);
            }
        } else {
            self.status = "Media replacement failed".to_string();
            cx.notify();
        }
    }

    fn dialog_export(&mut self) {
        let tx = self.ui_tx.clone();
        let ext = self.export_ui.container.extension().to_string();
        std::thread::spawn(move || {
            let file = rfd::FileDialog::new()
                .set_title("Export video")
                .set_file_name(format!("qdit-export.{ext}"))
                .add_filter("Video", &[ext.as_str()])
                .save_file();
            let _ = tx.send(UiMsg::ExportPicked(file));
        });
    }

    fn dialog_open_project(&mut self) {
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let file = rfd::FileDialog::new()
                .set_title("Open Qdit project")
                .add_filter("Qdit project", &["qdit"])
                .add_filter("Legacy JSON project", &["json"])
                .pick_file();
            let _ = tx.send(UiMsg::ProjectPicked(file));
        });
    }

    fn dialog_inspect_project(&mut self) {
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let file = rfd::FileDialog::new()
                .set_title("Inspect Qdit project")
                .add_filter("Qdit project", &["qdit"])
                .add_filter("Legacy JSON project", &["json"])
                .pick_file();
            let _ = tx.send(UiMsg::InspectPicked(file));
        });
    }

    fn dialog_save_project(&mut self) {
        if let Some(path) = self.project_path.clone() {
            self.save_project_to(path);
            return;
        }
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let file = rfd::FileDialog::new()
                .set_title("Save Qdit project")
                .set_file_name("project.qdit")
                .add_filter("Qdit project", &["qdit"])
                .add_filter("Legacy JSON project", &["json"])
                .save_file();
            let _ = tx.send(UiMsg::ProjectSavePicked(file));
        });
    }

    fn dialog_save_project_as(&mut self, as_qdit: bool) {
        let tx = self.ui_tx.clone();
        let stem = self
            .project_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| {
                let name = self.project.name.trim();
                if name.is_empty() {
                    "project".to_string()
                } else {
                    name.to_string()
                }
            });
        std::thread::spawn(move || {
            let (title, extension, filter) = if as_qdit {
                ("Save Qdit project", "qdit", "Qdit project")
            } else {
                ("Save project as JSON", "json", "JSON project")
            };
            let file = rfd::FileDialog::new()
                .set_title(title)
                .set_file_name(format!("{stem}.{extension}"))
                .add_filter(filter, &[extension])
                .save_file();
            let file = file.map(|mut path| {
                path.set_extension(extension);
                path
            });
            let _ = tx.send(UiMsg::ProjectSavePicked(file));
        });
    }

    /// Force the binary container even when the project already has a legacy
    /// JSON path. Used by the project properties tool.
    fn dialog_save_project_qdit(&mut self) {
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let file = rfd::FileDialog::new()
                .set_title("Save Qdit project as .qdit")
                .set_file_name("project.qdit")
                .add_filter("Qdit project", &["qdit"])
                .save_file();
            let _ = tx.send(UiMsg::ProjectSavePicked(file));
        });
    }

    fn begin_prop_edit(&mut self, field: ProjectProp, cx: &mut Context<Self>) {
        if self.props_edit.is_some() {
            self.commit_prop_edit(cx);
        }
        let text = match field {
            ProjectProp::Name => self.project.name.clone(),
            ProjectProp::Width => self.project.width.to_string(),
            ProjectProp::Height => self.project.height.to_string(),
            ProjectProp::Fps => fps_text(self.project.fps),
            ProjectProp::SampleRate => self.project.sample_rate.to_string(),
            ProjectProp::BackgroundAlpha => self.project.background_alpha.to_string(),
            ProjectProp::Crop => {
                let (x, y, w, h) = self.project.crop_pixels();
                format!("{x},{y},{w},{h}")
            }
        };
        self.props_edit = Some(ProjectPropsEdit { field, text });
        cx.notify();
    }

    fn commit_prop_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.props_edit.take() else {
            return;
        };
        let text = edit.text.trim().to_string();
        match edit.field {
            ProjectProp::Name => {
                if text.is_empty() {
                    self.status = "Project name cannot be empty".to_string();
                    cx.notify();
                    return;
                }
                if text == self.project.name {
                    return;
                }
                self.push_undo();
                self.project.name = text;
                self.persist();
                self.status = "Project name updated".to_string();
            }
            ProjectProp::Width | ProjectProp::Height => {
                let Ok(value) = text.parse::<u32>() else {
                    self.status = "Resolution must be a whole number".to_string();
                    cx.notify();
                    return;
                };
                let (width, height) = if edit.field == ProjectProp::Width {
                    (value, self.project.height)
                } else {
                    (self.project.width, value)
                };
                if width < 16 || height < 16 {
                    self.status = "Resolution must be at least 16x16".to_string();
                    cx.notify();
                    return;
                }
                self.set_project_resolution(width, height, cx);
            }
            ProjectProp::Fps => {
                let Ok(value) = text.parse::<f32>() else {
                    self.status = "Frame rate must be a number".to_string();
                    cx.notify();
                    return;
                };
                if value < 1.0 || !value.is_finite() {
                    self.status = "Frame rate must be at least 1".to_string();
                    cx.notify();
                    return;
                }
                self.set_project_fps(value, cx);
            }
            ProjectProp::SampleRate => {
                let Ok(value) = text.parse::<u32>() else {
                    self.status = "Sample rate must be a whole number".to_string();
                    cx.notify();
                    return;
                };
                let value = value.clamp(8000, 192_000);
                if value == self.project.sample_rate {
                    return;
                }
                self.push_undo();
                self.project.sample_rate = value;
                self.persist();
                self.request_audio_mix();
                self.status = format!("Project sample rate: {value} Hz");
            }
            ProjectProp::BackgroundAlpha => {
                let Ok(value) = text.parse::<u8>() else {
                    self.status = "Alpha must be 0–255".to_string();
                    cx.notify();
                    return;
                };
                if value == self.project.background_alpha {
                    return;
                }
                self.push_undo();
                self.project.background_alpha = value;
                self.mark_dirty(cx, true);
                self.status = format!("Background alpha: {value}");
            }
            ProjectProp::Crop => {
                let parts: Vec<u32> = text
                    .split(',')
                    .filter_map(|part| part.trim().parse::<u32>().ok())
                    .collect();
                if parts.len() != 4 {
                    self.status = "Crop must be X,Y,WIDTH,HEIGHT".to_string();
                    cx.notify();
                    return;
                }
                self.set_project_crop(parts[0], parts[1], parts[2], parts[3], cx);
            }
        }
        cx.notify();
    }

    fn close_project_props(&mut self, cx: &mut Context<Self>) {
        if self.props_edit.is_some() {
            self.commit_prop_edit(cx);
        }
        self.show_props = false;
        cx.notify();
    }

    fn prop_edit_button(
        &self,
        cx: &mut Context<Self>,
        field: ProjectProp,
        value: String,
        slot: (&'static str, usize),
    ) -> impl IntoElement {
        let editing = self
            .props_edit
            .as_ref()
            .is_some_and(|edit| edit.field == field);
        let label = if editing {
            self.props_edit
                .as_ref()
                .map(|edit| edit.text.clone())
                .unwrap_or(value)
        } else {
            value
        };
        div()
            .id(slot)
            .h(px(26.))
            .min_w(px(72.))
            .px_2()
            .flex()
            .items_center()
            .rounded_md()
            .bg(if editing { accent_soft() } else { ghost() })
            .border_1()
            .border_color(if editing { accent_line() } else { line_soft() })
            .cursor_pointer()
            .text_xs()
            .text_color(if editing { rgb(ACCENT) } else { rgb(TEXT) })
            .hover(|style| style.bg(ghost_hover()))
            .child(SharedString::from(label))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    if this
                        .props_edit
                        .as_ref()
                        .is_some_and(|edit| edit.field == field)
                    {
                        this.commit_prop_edit(cx);
                    } else {
                        this.begin_prop_edit(field, cx);
                    }
                    cx.stop_propagation();
                }),
            )
    }

    fn save_project_to(&mut self, mut path: PathBuf) {
        if path.extension().is_none() {
            path.set_extension("qdit");
        }
        let project = self.project.clone();
        let assets = self.assets.clone();
        let decode = self.decode_args();
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let thumbnail = project_thumbnail_bmp(&project, &assets, decode.as_deref());
            let result = project.save_with_thumbnail(&path, thumbnail.as_deref());
            let message = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
            let _ = tx.send(UiMsg::ProjectSaved(path, message));
        });
    }

    // -------------------------------------------------------- recent projects

    fn save_recents(&self) {
        save_recent_projects(&self.recents);
    }

    fn remember_recent_project(&mut self, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let name = canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| canonical.display().to_string());
        let previous_thumb = self
            .recents
            .iter()
            .find(|entry| entry.path == canonical)
            .and_then(|entry| entry.thumb.clone())
            .filter(|thumb| thumb.is_file())
            .or_else(|| {
                let thumb = recent_thumb_path(&canonical);
                thumb.is_file().then_some(thumb)
            });
        self.recents.retain(|entry| entry.path != canonical);
        self.recents.insert(
            0,
            RecentProject {
                path: canonical.clone(),
                name,
                thumb: previous_thumb,
            },
        );
        if self.recents.len() > RECENT_LIMIT {
            for evicted in self.recents.split_off(RECENT_LIMIT) {
                if let Some(thumb) = evicted.thumb {
                    let _ = std::fs::remove_file(thumb);
                }
                self.recent_thumbs.remove(&evicted.path);
            }
        }
        self.pending_recent_thumb = Some(canonical.clone());
        if !self.recent_thumbs.contains_key(&canonical)
            && let Some(file) = self
                .recents
                .iter()
                .find(|entry| entry.path == canonical)
                .and_then(|entry| entry.thumb.clone())
            && let Some(image) = load_recent_thumb(&file)
        {
            self.recent_thumbs.insert(canonical, image);
        }
        self.save_recents();
    }

    fn remove_recent_project(&mut self, path: &Path) {
        let mut thumb = None;
        self.recents.retain(|entry| {
            if entry.path.as_path() == path {
                thumb = entry.thumb.clone();
                false
            } else {
                true
            }
        });
        if let Some(thumb) = thumb {
            let _ = std::fs::remove_file(thumb);
        }
        self.recent_thumbs.remove(path);
        self.save_recents();
    }

    fn open_recent_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !path.is_file() {
            self.remove_recent_project(&path);
            self.show_message(
                "Project not found",
                &format!(
                    "{}\n\nThe project could not be found. Its entry was removed from Open Recent.",
                    friendly_path(&path)
                ),
            );
            self.status = format!("Removed missing recent project {}", friendly_path(&path));
            cx.notify();
            return;
        }
        self.open_project(path, cx);
    }

    fn store_recent_thumbnail(&mut self, project: &Path, width: u32, height: u32, bgra: &[u8]) {
        if width == 0 || height == 0 || bgra.len() != (width as usize) * (height as usize) * 4 {
            return;
        }
        let source = crate::media::ImageBuf {
            width,
            height,
            bgra: Arc::new(bgra.to_vec()),
        };
        let thumb = crate::assets::resize_cover(
            &source,
            RECENT_THUMB_W,
            RECENT_THUMB_H,
            crate::render::ScaleFilter::Bilinear,
        );
        let file = recent_thumb_path(project);
        if store_recent_thumb_file(&file, &thumb)
            && let Some(entry) = self
                .recents
                .iter_mut()
                .find(|entry| entry.path.as_path() == project)
        {
            entry.thumb = Some(file);
        }
        if let Some(image) = bgra_image(thumb.width, thumb.height, thumb.bgra.as_ref().clone()) {
            self.recent_thumbs.insert(project.to_path_buf(), image);
        }
        self.save_recents();
    }

    fn show_message(&mut self, title: &str, body: &str) {
        self.message_box = Some(MessageBox {
            title: title.to_string(),
            body: body.to_string(),
        });
    }

    fn recent_menu_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.recents.is_empty() {
            return div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_3()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child("No recent projects"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FAINT))
                        .child("Open a project and it will appear here"),
                )
                .into_any_element();
        }
        let entries = self.recents.clone();
        let mut list = div()
            .id("recent-menu-list")
            .flex()
            .flex_col()
            .gap(px(1.))
            .max_h(px(430.))
            .overflow_y_scroll();
        for (index, entry) in entries.into_iter().enumerate() {
            let path = entry.path.clone();
            let existing = path.is_file();
            let thumb = self.recent_thumbs.get(&path).cloned();
            let thumb_el: AnyElement = if let Some(thumb) = thumb {
                div()
                    .w(px(64.))
                    .h(px(36.))
                    .flex_none()
                    .overflow_hidden()
                    .rounded_md()
                    .bg(rgb(PANEL_3))
                    .border_1()
                    .border_color(line_soft())
                    .child(
                        img(ImageSource::Render(thumb))
                            .object_fit(ObjectFit::Cover)
                            .size_full(),
                    )
                    .into_any_element()
            } else {
                div()
                    .w(px(64.))
                    .h(px(36.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .bg(rgb(PANEL_3))
                    .border_1()
                    .border_color(line_soft())
                    .child(Icon::Movie.el(15.).text_color(rgb(FAINT)))
                    .into_any_element()
            };
            list = list.child(
                div()
                    .id(("recent-project", index))
                    .h(px(46.))
                    .w_full()
                    .px_1p5()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(accent_soft()))
                    .child(thumb_el)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .truncate()
                                    .child(SharedString::from(entry.name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .truncate()
                                    .child(SharedString::from(friendly_path(&path))),
                            ),
                    )
                    .when(!existing, |el| {
                        el.child(Icon::Warning.el(13.).text_color(rgb(AMBER)))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            this.open_submenu = None;
                            this.context_menu = None;
                            this.key_menu = None;
                            this.open_recent_project(path.clone(), cx);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            );
        }
        list.into_any_element()
    }

    fn open_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        match Project::load(&path) {
            Ok(project) => {
                self.stop_playback();
                let paths = project.media_paths();
                self.project = project;
                self.audio_mix_due = None;
                if let Some((path, _)) = self.audio_cache.take() {
                    let _ = std::fs::remove_file(path);
                }
                self.audio_levels = None;
                let images: Vec<Arc<RenderImage>> = std::mem::take(&mut self.thumbs)
                    .into_values()
                    .chain(std::mem::take(&mut self.filmstrips).into_values().flatten())
                    .collect();
                self.retire_images(images);
                let keep: HashSet<PathBuf> = paths.iter().cloned().collect();
                self.assets.retain_paths(&keep);
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.project_path = Some(path.clone());
                self.preview_size = preview_dims(&self.project);
                self.preview_reset = true;
                self.selection.clear();
                self.blur_draw_mode = false;
                self.blur_drag = None;
                self.inspector_dropdown = None;
                self.playhead = 0.0;
                self.revision += 1;
                self.assets.clear_scaled();
                self.refresh_missing_assets();
                self.status = format!("Opened {}", path.display());
                if !paths.is_empty() {
                    self.spawn_asset_load(paths, false, None);
                }
                self.preview_reset = true;
                self.request_preview(false);
                self.remember_recent_project(&path);
                if self.project.duration() <= 0.0 {
                    self.pending_recent_thumb = None;
                }
                self.persist();
                cx.notify();
            }
            Err(err) => {
                self.error = Some(format!("{err:#}"));
                cx.notify();
            }
        }
    }

    fn new_project(&mut self, cx: &mut Context<Self>) {
        self.stop_playback();
        self.project = Project::new("Untitled");
        self.project.background = self.default_background;
        self.project.background_alpha = self.default_background_alpha;
        self.audio_mix_due = None;
        if let Some((path, _)) = self.audio_cache.take() {
            let _ = std::fs::remove_file(path);
        }
        self.audio_levels = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.project_path = None;
        self.pending_recent_thumb = None;
        self.selection.clear();
        self.blur_draw_mode = false;
        self.blur_drag = None;
        self.inspector_dropdown = None;
        self.playhead = 0.0;
        self.preview_size = preview_dims(&self.project);
        self.preview_reset = true;
        self.revision += 1;
        let images: Vec<Arc<RenderImage>> = std::mem::take(&mut self.thumbs)
            .into_values()
            .chain(std::mem::take(&mut self.filmstrips).into_values().flatten())
            .collect();
        self.retire_images(images);
        self.assets.retain_paths(&HashSet::new());
        self.missing_assets.clear();
        self.status = "New project".to_string();
        self.persist();
        self.preview_reset = true;
        self.request_preview(false);
        cx.notify();
    }

    // ---------------------------------------------------------------- export

    fn handle_export_event(&mut self, event: ExportEvent, cx: &mut Context<Self>) {
        match event {
            ExportEvent::Progress(progress) => {
                if let Some(run) = &mut self.export_run {
                    run.progress = Some(progress);
                }
            }
            ExportEvent::Preview {
                width,
                height,
                data,
            } => {
                if let Some(image) = bgra_image(width, height, data) {
                    if let Some(run) = &mut self.export_run {
                        run.preview = Some(image);
                    }
                }
            }
            ExportEvent::Log(line) => {
                if let Some(run) = &mut self.export_run {
                    run.log = line.clone();
                }
                self.status = line;
            }
            ExportEvent::Done(report) => {
                if let Some(run) = &mut self.export_run {
                    run.output = Some(report.output.clone());
                    run.done = Some(format!(
                        "{} · {} frames · {:.1}s · {}",
                        report.output.display(),
                        report.frames,
                        report.elapsed,
                        report.encoder
                    ));
                    run.progress = Some(ExportProgress {
                        fraction: 1.0,
                        phase: "Done".into(),
                        fps: report.frames as f32 / report.elapsed.max(0.001) as f32,
                        eta_secs: None,
                    });
                }
                self.status = format!("Exported {}", report.output.display());
            }
            ExportEvent::Failed(err) => {
                if let Some(run) = &mut self.export_run {
                    run.failed = Some(err.clone());
                }
                self.status = "Export failed".to_string();
            }
        }
        cx.notify();
    }

    fn start_export(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(hw) = self.hw.clone() else {
            self.error = Some("Hardware probe is still running".to_string());
            return;
        };
        let settings = self.export_ui.settings(path.clone(), &self.project);
        let project = self.project.clone();
        let assets = self.assets.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let (ev_tx, ev_rx) = unbounded::<ExportEvent>();
        let ui_tx = self.ui_tx.clone();
        let cancel_thread = cancel.clone();
        self.export_run = Some(ExportRun {
            cancel,
            progress: Some(ExportProgress {
                fraction: 0.0,
                phase: "Starting".into(),
                fps: 0.0,
                eta_secs: None,
            }),
            preview: None,
            output: None,
            log: String::new(),
            done: None,
            failed: None,
        });
        self.show_export = true;
        self.show_props = false;
        self.props_edit = None;
        std::thread::spawn(move || {
            let result = export::export(
                &project,
                &assets,
                &settings,
                &hw,
                &cancel_thread,
                &ev_tx,
                |_| {},
            );
            match result {
                Ok(report) => {
                    let _ = ev_tx.send(ExportEvent::Done(report));
                }
                Err(err) => {
                    let _ = ev_tx.send(ExportEvent::Failed(format!("{err:#}")));
                }
            }
        });
        std::thread::spawn(move || {
            for event in ev_rx {
                if ui_tx.send(UiMsg::Export(event)).is_err() {
                    break;
                }
            }
        });
        cx.notify();
    }

    // ------------------------------------------------------------------ views

    /// The menu strip that lives inside the title bar.
    fn menu_strip(&mut self, cx: &mut Context<Self>) -> Div {
        let mut bar = div().flex().items_center().gap(px(2.)).h_full().flex_none();
        for (index, (label, width)) in MENUS.iter().enumerate() {
            let open = self.open_menu == Some(index);
            bar = bar.child(
                div()
                    .id(("menubar", index))
                    .w(px(*width))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if open {
                        accent_soft()
                    } else {
                        rgba(0x00000000)
                    })
                    .text_xs()
                    .text_color(if open { rgb(ACCENT) } else { rgb(MUTED) })
                    .hover(move |style| {
                        style
                            .bg(if open { accent_soft() } else { ghost_hover() })
                            .text_color(if open { rgb(ACCENT) } else { rgb(TEXT) })
                    })
                    .child(SharedString::from(*label))
                    .child(Icon::ChevronDown.el(9.).text_color(if open {
                        rgb(ACCENT)
                    } else {
                        rgb(FAINT)
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.context_menu = None;
                            this.open_submenu = None;
                            this.open_menu = if this.open_menu == Some(index) {
                                None
                            } else {
                                Some(index)
                            };
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            );
        }
        bar
    }

    fn menu_dropdown(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(index) = self.open_menu else {
            return div().into_any_element();
        };
        let offset: f32 = MENU_BRAND_W + MENUS[..index].iter().map(|(_, w)| w + 2.0).sum::<f32>();
        let entries = menu_entries(index);

        // Find where an open submenu should attach.
        let mut cursor = MENU_PAD;
        let mut submenu: Option<(f32, SubmenuContent)> = None;
        for (row, entry) in entries.iter().enumerate() {
            match entry {
                MenuEntry::Item(..) => cursor += MENU_ITEM_H,
                MenuEntry::Separator => cursor += MENU_SEP_H,
                MenuEntry::Sub(_, children) => {
                    if self.open_submenu == Some(row) {
                        submenu = Some((cursor, SubmenuContent::Entries(children.clone())));
                    }
                    cursor += MENU_ITEM_H;
                }
                MenuEntry::RecentProjects => {
                    if self.open_submenu == Some(row) {
                        submenu = Some((cursor, SubmenuContent::Recent));
                    }
                    cursor += MENU_ITEM_H;
                }
            }
        }

        let mut panel = div()
            .absolute()
            .left(px(offset))
            .top(px(MENU_TOP))
            .w(px(MENU_W))
            .flex()
            .flex_col()
            .gap(px(1.))
            .p_1()
            .bg(with_alpha(PANEL_2, 0xfa))
            .border_1()
            .border_color(line())
            .rounded_xl()
            .shadow_lg();

        for (row, entry) in entries.into_iter().enumerate() {
            match entry {
                MenuEntry::Separator => {
                    panel = panel.child(
                        div()
                            .h(px(MENU_SEP_H))
                            .w_full()
                            .flex()
                            .items_center()
                            .child(div().h(px(1.)).w_full().bg(line_soft())),
                    );
                }
                MenuEntry::Item(label, shortcut, action) => {
                    panel = panel.child(menu_item_row(
                        cx,
                        label,
                        shortcut,
                        action,
                        ("menu-item", index * 1000 + row),
                        true,
                    ));
                }
                MenuEntry::Sub(label, _) => {
                    let is_open = self.open_submenu == Some(row);
                    panel = panel.child(menu_submenu_row(cx, label, row, is_open));
                }
                MenuEntry::RecentProjects => {
                    let is_open = self.open_submenu == Some(row);
                    panel = panel.child(menu_submenu_row(cx, "Open Recent", row, is_open));
                }
            }
        }

        if let Some((top, content)) = submenu {
            let recent = matches!(content, SubmenuContent::Recent);
            let mut sub = div()
                .absolute()
                .left(px(MENU_W - 6.0))
                .top(px(top))
                .w(px(if recent {
                    MENU_SUB_W + 96.0
                } else {
                    MENU_SUB_W
                }))
                .flex()
                .flex_col()
                .gap(px(1.))
                .p_1()
                .bg(with_alpha(PANEL_2, 0xfc))
                .border_1()
                .border_color(line())
                .rounded_xl()
                .shadow_lg();
            match content {
                SubmenuContent::Entries(children) => {
                    for (row, entry) in children.into_iter().enumerate() {
                        match entry {
                            MenuEntry::Separator => {
                                sub = sub.child(
                                    div()
                                        .h(px(MENU_SEP_H))
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .child(div().h(px(1.)).w_full().bg(line_soft())),
                                );
                            }
                            MenuEntry::Item(label, shortcut, action) => {
                                sub = sub.child(menu_item_row(
                                    cx,
                                    label,
                                    shortcut,
                                    action,
                                    ("menu-sub-item", row),
                                    false,
                                ));
                            }
                            MenuEntry::Sub(..) | MenuEntry::RecentProjects => {}
                        }
                    }
                }
                SubmenuContent::Recent => {
                    sub = sub.child(self.recent_menu_content(cx));
                }
            }
            panel = panel.child(sub);
        }

        panel.into_any_element()
    }

    fn adjust_effects(&mut self, action: MenuAction, cx: &mut Context<Self>) {
        let Some(clip_id) = self.primary_selection() else {
            self.status = "Select a layer first".to_string();
            cx.notify();
            return;
        };
        let Some(clip) = self.project.clip(clip_id).map(|(_, clip)| clip.clone()) else {
            return;
        };
        let (mut brightness, mut contrast, mut saturation) =
            (clip.brightness, clip.contrast, clip.saturation);
        match action {
            MenuAction::BrightUp => brightness += 0.05,
            MenuAction::BrightDown => brightness -= 0.05,
            MenuAction::ContrastUp => contrast += 0.05,
            MenuAction::ContrastDown => contrast -= 0.05,
            MenuAction::SatUp => saturation += 0.05,
            MenuAction::SatDown => saturation -= 0.05,
            _ => {}
        }
        self.push_undo();
        self.project
            .set_effects(clip_id, brightness, contrast, saturation);
        self.mark_dirty(cx, true);
    }

    fn key_at_playhead(&self) -> Option<(ClipId, f64)> {
        let clip_id = self.primary_selection()?;
        let (_, clip) = self.project.clip(clip_id)?;
        Some((clip_id, (self.playhead - clip.start).max(0.0)))
    }

    fn run_menu_action(
        &mut self,
        action: MenuAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use MenuAction::*;
        match action {
            Import => self.dialog_import(),
            Open => self.dialog_open_project(),
            Save => self.dialog_save_project(),
            SaveAsQdit => self.dialog_save_project_as(true),
            SaveAsJson => self.dialog_save_project_as(false),
            New => self.new_project(cx),
            Export => {
                self.show_export = true;
                self.show_settings = false;
                self.show_props = false;
                self.props_edit = None;
            }
            Undo => self.undo(cx),
            Redo => self.redo(cx),
            Split => self.split(cx),
            Delete => self.delete_selected(cx),
            Settings => self.open_settings(cx),
            ZoomIn => self.zoom(1.25, cx),
            ZoomOut => self.zoom(0.8, cx),
            ToggleSnap => self.toggle_snap(cx),
            Duplicate => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.duplicate_clip(clip_id);
                    self.mark_dirty(cx, true);
                } else {
                    self.status = "Select a layer first".to_string();
                }
            }
            ReplaceMedia => match self.primary_selection() {
                Some(clip_id) => self.dialog_replace_media(clip_id),
                None => self.status = "Select a layer first".to_string(),
            },
            ProjectProperties => {
                self.show_props = true;
                self.show_settings = false;
                self.show_export = false;
                self.show_keybinds = false;
                self.open_menu = None;
                self.open_submenu = None;
                self.props_edit = None;
            }
            ViewProject => {
                self.show_props = false;
                self.props_edit = None;
                self.show_settings = false;
                self.show_export = false;
                self.show_keybinds = false;
                self.open_menu = None;
                self.open_submenu = None;
                self.dialog_inspect_project();
            }
            Integration => {
                self.show_integration = true;
                self.show_props = false;
                self.props_edit = None;
                self.show_settings = false;
                self.show_export = false;
                self.show_keybinds = false;
                self.open_menu = None;
                self.open_submenu = None;
                self.integration_message = None;
            }
            ToggleLoop => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.toggle_repeat(clip_id);
                    self.mark_dirty(cx, true);
                }
            }
            ResetTransform => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.reset_transform(clip_id);
                    self.mark_dirty(cx, true);
                    self.retrack_motion_if_calculated(clip_id, cx);
                }
            }
            CycleBlend => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.cycle_blend(clip_id);
                    self.mark_dirty(cx, true);
                }
            }
            AddVideoTrack => {
                self.push_undo();
                self.project.add_track(TrackKind::Video, "Video");
                self.mark_dirty(cx, true);
            }
            AddAudioTrack => {
                self.push_undo();
                self.project.add_track(TrackKind::Audio, "Audio");
                self.mark_dirty(cx, true);
            }
            AddKey => {
                if let Some((clip_id, elapsed)) = self.key_at_playhead() {
                    self.push_undo();
                    self.project.add_transform_key(clip_id, elapsed);
                    self.mark_dirty(cx, true);
                }
            }
            RemoveKey => {
                if let Some((clip_id, elapsed)) = self.key_at_playhead() {
                    self.push_undo();
                    self.project.remove_transform_key(clip_id, elapsed);
                    self.mark_dirty(cx, true);
                }
            }
            ToggleEase => {
                if let Some(clip_id) = self.primary_selection() {
                    if let Some((_, clip)) = self.project.clip(clip_id) {
                        let elapsed = (self.playhead - clip.start).max(0.0);
                        self.push_undo();
                        self.project.cycle_key_ease(clip_id, elapsed);
                        self.mark_dirty(cx, true);
                    }
                }
            }
            ClearKeys => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.clear_transform_keys(clip_id);
                    self.mark_dirty(cx, true);
                }
            }
            GoStart => self.step(-1e9, cx),
            GoEnd => self.step(1e9, cx),
            BrightUp | BrightDown | ContrastUp | ContrastDown | SatUp | SatDown => {
                self.adjust_effects(action, cx)
            }
            ResetEffects => {
                if let Some(clip_id) = self.primary_selection() {
                    self.push_undo();
                    self.project.reset_effects(clip_id);
                    self.mark_dirty(cx, true);
                }
            }
            ShowComposition => {
                if self.detached_panel == Some(DetachedPanel::Preview) {
                    self.rejoin_panel(cx);
                } else {
                    self.show_preview = !self.show_preview;
                }
            }
            ShowTimeline => {
                if self.detached_panel == Some(DetachedPanel::Timeline) {
                    self.rejoin_panel(cx);
                } else {
                    self.show_timeline = !self.show_timeline;
                }
            }
            DetachComposition => self.detach_panel(DetachedPanel::Preview, cx),
            DetachTimeline => self.detach_panel(DetachedPanel::Timeline, cx),
            Rejoin => self.rejoin_panel(cx),
            ToggleGizmoSnap => self.toggle_gizmo_snap(cx),
            ToggleCull => {
                self.project.cull_offscreen = !self.project.cull_offscreen;
                self.status = if self.project.cull_offscreen {
                    "Culling layers outside the camera view".to_string()
                } else {
                    "Rendering all layers, even off-screen".to_string()
                };
                self.mark_dirty(cx, false);
                self.request_preview(false);
            }
            ResetRenderView => {
                self.preview_zoom = 1.0;
                self.preview_pan = (0.0, 0.0);
                self.status = "Render view reset".to_string();
            }
            Keybinds => {
                self.show_keybinds = true;
                self.keybind_capture = None;
                self.show_export = false;
                self.show_settings = false;
                self.show_props = false;
                self.props_edit = None;
                self.open_menu = None;
            }
            About => self.open_about_window(cx),
        }
        cx.notify();
    }

    fn open_about_window(&mut self, cx: &mut Context<Self>) {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(660.), px(600.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("About Qdit".into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            window_min_size: Some(size(px(420.), px(380.))),
            ..Default::default()
        };
        match cx.open_window(options, |_, cx| cx.new(|_| AboutView::new())) {
            Ok(_) => {
                self.status = "About Qdit".to_string();
            }
            Err(err) => self.error = Some(format!("could not open About: {err:#}")),
        }
    }

    fn titlebar(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let maximized = window.is_maximized();
        let title = self
            .project_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.project.name.clone());
        let ram_text = self
            .ram_mb
            .map(|(used, total, own)| {
                if total >= 1024 {
                    format!(
                        "RAM {:.1}/{:.0} GB  ·  Qdit {} MB",
                        used as f64 / 1024.0,
                        total as f64 / 1024.0,
                        own
                    )
                } else {
                    format!("RAM {used}/{total} MB  ·  Qdit {own} MB")
                }
            })
            .unwrap_or_else(|| "RAM —".to_string());

        let export = div()
            .id("export")
            .flex()
            .items_center()
            .gap_1p5()
            .h(px(28.))
            .px_3()
            .rounded_full()
            .bg(rgb(ACCENT))
            .text_color(rgb(INK))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(ACCENT_HI)))
            .child(Icon::Export.el(14.).text_color(rgb(INK)))
            .child(div().text_xs().child("Export"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.show_export = true;
                this.show_settings = false;
                this.show_props = false;
                this.props_edit = None;
                cx.notify();
            }));

        let left_drag = div()
            .flex()
            .items_center()
            .gap_2()
            .w(px(MENU_BRAND_W))
            .flex_none()
            .pl_3()
            .pr_2()
            .h_full()
            .child(
                div()
                    .w(px(22.))
                    .h(px(22.))
                    .overflow_hidden()
                    .rounded_md()
                    .bg(ghost())
                    .when_some(self.logo.clone(), |el, logo| {
                        el.child(
                            img(ImageSource::Render(logo))
                                .object_fit(ObjectFit::Cover)
                                .size_full(),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .child(div().text_sm().text_color(rgb(TEXT)).child("Qdit"))
                    .child(div().text_xs().text_color(rgb(FAINT)).child("/"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .truncate()
                            .child(SharedString::from(title)),
                    ),
            );

        let menus = self.menu_strip(cx);

        let mid_drag = div()
            .flex_1()
            .min_w(px(40.))
            .h_full()
            .flex()
            .items_center()
            .justify_end()
            .overflow_hidden()
            .pr_3()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .truncate()
                    .child(SharedString::from(ram_text)),
            );

        #[cfg(windows)]
        let (left_drag, mid_drag) = (
            left_drag.window_control_area(WindowControlArea::Drag),
            mid_drag.window_control_area(WindowControlArea::Drag),
        );
        #[cfg(not(windows))]
        let (left_drag, mid_drag) = {
            let handler = |window: &mut Window, event: &MouseDownEvent| {
                if event.click_count == 2 {
                    window.titlebar_double_click();
                } else {
                    window.start_window_move();
                }
            };
            (
                left_drag.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                        handler(window, event);
                        cx.notify();
                    }),
                ),
                mid_drag.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                        handler(window, event);
                        cx.notify();
                    }),
                ),
            )
        };

        let window_button = |id: &'static str, icon: Icon| {
            div()
                .id(id)
                .w(px(40.))
                .h(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .child(icon.el(14.).text_color(rgb(MUTED)))
        };

        let minimize = {
            let button =
                window_button("tb-min", Icon::Minimize).hover(|style| style.bg(ghost_hover()));
            #[cfg(windows)]
            let button = button.window_control_area(WindowControlArea::Min);
            #[cfg(not(windows))]
            let button = button.on_click(cx.listener(|_, _: &gpui::ClickEvent, window, _| {
                window.minimize_window();
            }));
            button
        };

        let maximize = {
            let icon = if maximized {
                Icon::Duplicate
            } else {
                Icon::Maximize
            };
            let button = window_button("tb-max", icon).hover(|style| style.bg(ghost_hover()));
            #[cfg(windows)]
            let button = button.window_control_area(WindowControlArea::Max);
            #[cfg(not(windows))]
            let button = button.on_click(cx.listener(|_, _: &gpui::ClickEvent, window, _| {
                window.zoom_window();
            }));
            button
        };

        let close = {
            let button = window_button("tb-close", Icon::Close)
                .hover(|style| style.bg(rgb(DANGER)).text_color(rgb(INK)));
            #[cfg(windows)]
            let button = button.window_control_area(WindowControlArea::Close);
            #[cfg(not(windows))]
            let button = button.on_click(cx.listener(|_, _: &gpui::ClickEvent, window, _| {
                window.remove_window();
            }));
            button
        };

        div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(44.))
            .w_full()
            .px_1()
            .bg(rgb(BG))
            .border_b_1()
            .border_color(line_soft())
            .child(left_drag)
            .child(menus)
            .child(div().w(px(6.)))
            .child(mid_drag)
            .child(export)
            .child(div().w(px(6.)))
            .child(minimize)
            .child(maximize)
            .child(close)
            .into_any_element()
    }

    fn splash_view(&mut self) -> AnyElement {
        let elapsed = self.splash_started.elapsed().as_secs_f32();
        // Indeterminate progress: eases toward 92% while the media engine warms
        // up, then finishes when the editor shows the first frame.
        let t = (elapsed / 2.6).clamp(0.0, 1.0);
        let progress = (0.06 + 0.86 * (t * (2.0 - t))).clamp(0.0, 1.0) as f32;
        let label = format!(
            "{}{}",
            self.splash_status,
            ".".repeat(((self.splash_started.elapsed().as_millis() / 400) % 4) as usize)
        );

        let mut art = div()
            .relative()
            .w_full()
            .aspect_ratio(1888.0 / 1056.0)
            .overflow_hidden()
            .bg(rgb(BG_STAGE));
        if let Some(splash) = self.splash_art.clone() {
            art = art.child(
                img(ImageSource::Render(splash))
                    .object_fit(ObjectFit::Cover)
                    .size_full(),
            );
        }
        art = art
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(2.))
                    .bg(ghost()),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .bottom_0()
                    .h(px(2.))
                    .w(px(SPLASH_W * progress))
                    .bg(rgb(ACCENT)),
            );

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_5()
            .bg(rgb(BG))
            .child(
                div()
                    .w(px(SPLASH_W))
                    .max_w_full()
                    .rounded_2xl()
                    .overflow_hidden()
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .child(art),
            )
            .child(
                div()
                    .w(px(SPLASH_W))
                    .max_w_full()
                    .px_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::SpinnerQuarter.el(14.).text_color(rgb(ACCENT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(SharedString::from(label)),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(Icon::Bolt.el(12.).text_color(rgb(FAINT)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child("FFmpeg · hardware accelerated"),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child("Qdit — multi-track video editor"),
            )
            .into_any_element()
    }

    fn audio_meter(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let width = self.meter_width;
        let measured = *self.meter_height.borrow();
        let bar_h = if measured > 1.0 {
            (measured - 180.0).clamp(48.0, 240.0)
        } else {
            180.0
        };
        let compact = bar_h < 140.0;
        let narrow = width < 120.0;
        let frac = |db: f32| ((db.clamp(-60.0, 0.0) + 60.0) / 60.0).clamp(0.0, 1.0);
        let (peak_l, peak_r, rms_l, rms_r) = (
            self.meter_db[0],
            self.meter_db[1],
            self.meter_db[2],
            self.meter_db[3],
        );
        let color_for = |db: f32| {
            if db > -3.0 {
                rgb(DANGER)
            } else if db > -12.0 {
                rgb(AMBER)
            } else {
                rgb(GREEN)
            }
        };
        let db_text = |db: f32| {
            if db <= -59.5 {
                "−∞".to_string()
            } else {
                format!("{db:.0}")
            }
        };

        let mut scale = div().relative().w(px(24.)).h(px(bar_h));
        for (db, label) in [
            (0.0f32, "0"),
            (-12.0, "-12"),
            (-24.0, "-24"),
            (-36.0, "-36"),
            (-48.0, "-48"),
            (-60.0, "-60"),
        ] {
            if compact && !matches!(label, "0" | "-24" | "-48") {
                continue;
            }
            let y = (1.0 - frac(db)) * bar_h - 6.0;
            scale = scale.child(
                div()
                    .absolute()
                    .right_0()
                    .top(px(y.max(0.0)))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().w(px(3.)).h(px(1.)).bg(with_alpha(MUTED, 0x77)))
                    .child(div().text_xs().text_color(rgb(FAINT)).child(label)),
            );
        }

        let bar = |peak_db: f32, rms_db: f32| {
            let color = color_for(peak_db);
            let fill = frac(rms_db) * bar_h;
            let peak_y = (frac(peak_db) * bar_h - 1.0).max(0.0);
            div()
                .relative()
                .flex_1()
                .h(px(bar_h))
                .rounded_full()
                .bg(with_alpha(BG_STAGE, 0xdd))
                .border_1()
                .border_color(line_soft())
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(fill))
                        .rounded_full()
                        .bg(with_alpha(
                            match peak_db {
                                db if db > -3.0 => DANGER,
                                db if db > -12.0 => AMBER,
                                _ => GREEN,
                            },
                            0xb8,
                        )),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(peak_y))
                        .h(px(2.))
                        .bg(color),
                )
        };

        let readout = |label: &'static str, db: f32| {
            let color = color_for(db);
            div()
                .flex_1()
                .h(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .gap_1()
                .rounded_md()
                .bg(with_alpha(BG_STAGE, 0xaa))
                .border_1()
                .border_color(line_soft())
                .child(div().text_xs().text_color(rgb(FAINT)).child(label))
                .child(
                    div()
                        .text_xs()
                        .text_color(color)
                        .child(SharedString::from(db_text(db))),
                )
        };

        let meter_height = self.meter_height.clone();
        let mut meter_row = div().w_full().flex().items_end().gap_2();
        if !narrow {
            meter_row = meter_row.child(scale);
        }
        meter_row = meter_row
            .child(bar(peak_l, rms_l))
            .child(bar(peak_r, rms_r));

        div()
            .relative()
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .px_1p5()
            .py_2()
            .bg(with_alpha(PANEL, 0xcc))
            .border_l_1()
            .border_color(line_soft())
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, _, _| {
                        *meter_height.borrow_mut() = f32_of(bounds.size.height);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            )
            .child(
                div()
                    .id("meter-resize")
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(5.))
                    .cursor_col_resize()
                    .hover(|style| style.bg(with_alpha(ACCENT, 0x44)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.meter_drag = Some((f32_of(event.position.x), this.meter_width));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_1()
                    .child(Icon::Waveform.el(12.).text_color(rgb(ACCENT)))
                    .child(div().text_xs().text_color(rgb(FAINT)).child("AUDIO"))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(rgb(FAINT)).child(if narrow {
                        "L/R"
                    } else {
                        "dB"
                    })),
            )
            .child(
                div()
                    .w_full()
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded_lg()
                    .bg(glass(0xd8))
                    .border_1()
                    .border_color(line_soft())
                    .child(meter_row)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(readout("L", peak_l))
                            .child(readout("R", peak_r)),
                    ),
            )
            .into_any_element()
    }

    fn icon_button(&self, icon: Icon, active: bool) -> Div {
        div()
            .w(px(28.))
            .h(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .bg(if active {
                accent_soft()
            } else {
                rgba(0x00000000)
            })
            .when(active, |el| el.border_1().border_color(accent_line()))
            .cursor_pointer()
            .hover(move |style| style.bg(if active { accent_soft() } else { ghost_hover() }))
            .child(
                icon.el(15.)
                    .text_color(if active { rgb(ACCENT) } else { rgb(MUTED) }),
            )
    }

    /// Full-window lock shown while audio is being processed for playback.
    /// Playback is paused and the workspace cannot be edited until the mix lands,
    /// which is what guarantees picture and sound restart together.
    fn audio_lock_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        let angle = self.spinner_phase as f32 * 0.55;
        let current = self.current_loading_asset();
        let name = current
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Timeline audio mix".to_string());
        let stage = if self.audio_mixing {
            "Mixing timeline audio"
        } else {
            "Preparing the audio mix"
        };
        div()
            .id("audio-lock")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG_STAGE, 0xD6))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .w(px(360.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_xl()
                    .bg(glass_strong(0xf7))
                    .border_1()
                    .border_color(accent_line())
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::Spinner
                                    .el(20.)
                                    .text_color(rgb(ACCENT))
                                    .with_transformation(Transformation::rotate(radians(angle))),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(TEXT))
                                    .child("Processing audio"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(SharedString::from(stage)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .truncate()
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(GREEN))
                            .child("Playback is paused and will resume automatically"),
                    ),
            )
            .into_any_element()
    }

    /// Small progress card shown while imported assets are probed and cached.
    /// It disappears automatically when the queue drains, and playback resumes
    /// if it was paused or deferred for audio processing.
    fn asset_loading_popup(&self) -> AnyElement {
        let current = self.current_loading_asset();
        let total = self.loading_total.max(self.pending_assets.len()).max(1);
        let done = self.loading_done.min(total);
        let fraction = if current.is_none() {
            1.0
        } else {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        };
        let name = current
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Finalizing audio mix".to_string());
        let stage = current
            .as_ref()
            .map(|path| self.loading_stage(path))
            .unwrap_or("Preparing playback");
        let count = if current.is_some() {
            format!("{} of {total}", done.min(total - 1) + 1)
        } else {
            "Almost ready".to_string()
        };
        let angle = self.spinner_phase as f32 * 0.55;
        div()
            .id("asset-loading-popup")
            .absolute()
            .right(px(18.))
            .bottom(px(92.))
            .w(px(304.))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(glass_strong(0xf4))
            .border_1()
            .border_color(accent_line())
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::Spinner
                            .el(17.)
                            .text_color(rgb(ACCENT))
                            .with_transformation(Transformation::rotate(radians(angle))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .child("Preparing media"),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(SharedString::from(count)),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .truncate()
                    .child(SharedString::from(name)),
            )
            .child(
                div().h(px(3.)).w_full().rounded_full().bg(ghost()).child(
                    div()
                        .h_full()
                        .w(px(280.0 * fraction))
                        .rounded_full()
                        .bg(rgb(ACCENT)),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child(SharedString::from(stage)),
            )
            .when(self.resume_after_loading, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(GREEN))
                        .child("Playback will resume when ready"),
                )
            })
            .into_any_element()
    }

    fn preview_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tab = self.panel_header(DetachedPanel::Preview, None, cx);
        let mut preview_container = div()
            .relative()
            .flex_1()
            .h_full()
            .min_w(px(0.))
            .min_h(px(160.))
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(BG_STAGE))
            .overflow_hidden()
            .cursor_grab()
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.preview_pan_drag =
                        Some((f32_of(event.position.x), f32_of(event.position.y)));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| {
                    if this.preview_pan_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = match event.delta {
                    ScrollDelta::Pixels(p) => f32_of(p.y),
                    ScrollDelta::Lines(p) => p.y * 24.0,
                };
                let factor = (-delta * 0.0015).exp();
                this.preview_zoom = (this.preview_zoom * factor).clamp(0.2, 8.0);
                if (this.preview_zoom - 1.0).abs() < 0.02 {
                    this.preview_zoom = 1.0;
                }
                cx.stop_propagation();
                cx.notify();
            }));
        if let Some(frame) = self.preview.clone() {
            let zoom = self.preview_zoom;
            let pan = self.preview_pan;
            let aspect = self.preview_size.0.max(1) as f32 / self.preview_size.1.max(1) as f32;
            let dest_store = self.preview_dest.clone();
            let bounds_store = self.preview_bounds.clone();
            let backdrop = self.preview_blur.clone();
            let camera_border = with_alpha(
                rgb_u32([
                    255 - self.project.background[0],
                    255 - self.project.background[1],
                    255 - self.project.background[2],
                ]),
                0xff,
            );
            // Show a checkerboard behind the frame when the composition can
            // contain transparency (alpha background or chroma-keyed layers).
            let show_alpha = self.project.background_alpha < 255
                || self
                    .project
                    .tracks
                    .iter()
                    .any(|track| track.clips.iter().any(|clip| clip.chroma_key));
            preview_container = preview_container.child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let bw = f32::from(bounds.size.width);
                        let bh = f32::from(bounds.size.height);
                        if bw < 2.0 || bh < 2.0 {
                            return;
                        }
                        *bounds_store.borrow_mut() = bounds;
                        // Mica-like frosted backdrop: a tiny blurred copy of
                        // the camera frame, scaled to cover the viewport while
                        // preserving the project aspect ratio.
                        if let Some(blur) = backdrop.clone() {
                            let (cover_w, cover_h) = if bw / bh > aspect {
                                (bw, bw / aspect.max(0.01))
                            } else {
                                (bh * aspect.max(0.01), bh)
                            };
                            let cover = Bounds {
                                origin: point(
                                    px(f32::from(bounds.origin.x) + (bw - cover_w) * 0.5),
                                    px(f32::from(bounds.origin.y) + (bh - cover_h) * 0.5),
                                ),
                                size: size(px(cover_w), px(cover_h)),
                            };
                            let _ = window.paint_image(
                                bounds,
                                cover,
                                Corners::default(),
                                blur,
                                0,
                                false,
                            );
                            let tint = linear_gradient(
                                160.0,
                                linear_color_stop(with_alpha(BG, 0x60), 0.0),
                                linear_color_stop(with_alpha(BG_STAGE, 0xc8), 1.0),
                            );
                            window.paint_quad(quad(
                                bounds,
                                px(0.),
                                tint,
                                px(0.),
                                rgba(0x00000000),
                                Default::default(),
                            ));
                            let sheen = linear_gradient(
                                35.0,
                                linear_color_stop(with_alpha(ACCENT, 0x10), 0.0),
                                linear_color_stop(rgba(0x00000000), 0.65),
                            );
                            window.paint_quad(quad(
                                bounds,
                                px(0.),
                                sheen,
                                px(0.),
                                rgba(0x00000000),
                                Default::default(),
                            ));
                        }
                        let container_aspect = bw / bh;
                        let (fx, fy, fw, fh) = if container_aspect > aspect {
                            let fh = bh;
                            let fw = fh * aspect;
                            (
                                f32::from(bounds.origin.x) + (bw - fw) * 0.5,
                                f32::from(bounds.origin.y),
                                fw,
                                fh,
                            )
                        } else {
                            let fw = bw;
                            let fh = fw / aspect;
                            (
                                f32::from(bounds.origin.x),
                                f32::from(bounds.origin.y) + (bh - fh) * 0.5,
                                fw,
                                fh,
                            )
                        };
                        let center_x = f32::from(bounds.origin.x) + bw * 0.5;
                        let center_y = f32::from(bounds.origin.y) + bh * 0.5;
                        let dest = Bounds {
                            origin: point(
                                px(center_x + (fx - center_x) * zoom + pan.0),
                                px(center_y + (fy - center_y) * zoom + pan.1),
                            ),
                            size: size(px(fw * zoom), px(fh * zoom)),
                        };
                        *dest_store.borrow_mut() = dest;
                        if show_alpha {
                            let left = f32::from(dest.origin.x).max(f32::from(bounds.origin.x));
                            let top = f32::from(dest.origin.y).max(f32::from(bounds.origin.y));
                            let right = (f32::from(dest.origin.x) + f32::from(dest.size.width))
                                .min(f32::from(bounds.origin.x) + bw);
                            let bottom = (f32::from(dest.origin.y) + f32::from(dest.size.height))
                                .min(f32::from(bounds.origin.y) + bh);
                            let cell = 14.0f32;
                            let cols = ((right - left) / cell).ceil() as i32;
                            let rows = ((bottom - top) / cell).ceil() as i32;
                            for row in 0..rows.max(0) {
                                for col in 0..cols.max(0) {
                                    let x = left + col as f32 * cell;
                                    let y = top + row as f32 * cell;
                                    let shade = if (row + col) % 2 == 0 {
                                        CHECKER_A
                                    } else {
                                        CHECKER_B
                                    };
                                    window.paint_quad(quad(
                                        Bounds {
                                            origin: point(px(x), px(y)),
                                            size: size(
                                                px((right - x).min(cell)),
                                                px((bottom - y).min(cell)),
                                            ),
                                        },
                                        px(0.),
                                        rgb(shade),
                                        px(0.),
                                        rgba(0x00000000),
                                        Default::default(),
                                    ));
                                }
                            }
                        }
                        let _ = window.paint_image(
                            bounds,
                            dest,
                            Corners::default(),
                            frame.clone(),
                            0,
                            false,
                        );
                        // Thin camera-frame edge so the composition reads as a
                        // distinct surface over the mica backdrop.
                        window.paint_quad(quad(
                            dest,
                            px(0.),
                            rgba(0x00000000),
                            px(1.),
                            camera_border,
                            Default::default(),
                        ));
                    },
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            );
        } else {
            preview_container = preview_container.child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("No preview yet — import media to begin"),
            );
        }

        // Transform gizmo overlay for the selected visual clip.
        let selected_clip = self.selected_visual().cloned();
        if let Some(clip) = selected_clip {
            let geometry = self.gizmo_geom.clone();
            let clip_for_paint = clip.clone();
            let project_width = self.project.width;
            let project_height = self.project.height;
            let project_crop = self.project.crop_pixels();
            let paint_sample = self.project.transform_for(&clip, self.playhead);
            let view_zoom = self.preview_zoom;
            let view_pan = self.preview_pan;
            let painter = canvas(
                move |bounds, window, _| {
                    let mut geom = geometry.borrow_mut();
                    if geom.origin != bounds.origin || geom.size != bounds.size {
                        *geom = bounds;
                        window.refresh();
                    }
                },
                move |bounds, _, window, _| {
                    let Some(shape) = compute_gizmo_shape(
                        bounds,
                        project_width,
                        project_height,
                        project_crop,
                        &clip_for_paint,
                        paint_sample,
                        view_zoom,
                        view_pan,
                    ) else {
                        return;
                    };
                    let corners = shape.corners;
                    paint_gizmo_outline(window, &corners, true, with_alpha(ACCENT, 0x30), 4.0);
                    paint_gizmo_outline(window, &corners, true, with_alpha(ACCENT_HI, 0xee), 1.25);
                    let stem = [
                        (shape.top_mid.0, shape.top_mid.1),
                        (shape.knob.0, shape.knob.1),
                    ];
                    paint_gizmo_outline(window, &stem, false, with_alpha(ACCENT, 0x2c), 3.5);
                    paint_gizmo_outline(window, &stem, false, with_alpha(ACCENT, 0xb8), 1.15);
                    paint_gizmo_centre_dot(window, shape.center, ACCENT);
                    for corner in corners {
                        paint_gizmo_handle(window, corner, 11.0, ACCENT);
                    }
                    let skew_stem = [shape.edge_mids[3], shape.skew_knob];
                    paint_gizmo_outline(window, &skew_stem, false, with_alpha(VIOLET, 0x2c), 3.0);
                    paint_gizmo_outline(window, &skew_stem, false, with_alpha(VIOLET, 0xb8), 1.1);
                    for edge in shape.edge_mids {
                        paint_gizmo_handle(window, edge, 9.0, AMBER);
                    }
                    paint_gizmo_handle(window, shape.knob, 15.0, ACCENT);
                    paint_gizmo_handle(window, shape.skew_knob, 13.0, VIOLET);
                },
            )
            .absolute()
            .left_0()
            .top_0()
            .size_full();
            preview_container = preview_container.child(
                div()
                    .id("gizmo-layer")
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .cursor_move()
                    .child(painter)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.begin_gizmo_drag(event, cx);
                        }),
                    ),
            );
        }

        // Viewport blur mask: draw, move and resize directly over the camera.
        // The outline is an editing gizmo, so it only stays visible while the
        // Blur tab is open or the user is drawing; clicking away hides it.
        let blur_region = self.project.blur_at(self.playhead);
        let blur_gizmo_visible = self.blur_draw_mode
            || (blur_region.is_some() && self.inspector_tab == InspectorTab::Blur);
        if blur_gizmo_visible {
            let dest = self.preview_dest.clone();
            let crop = self.project.crop.clamped();
            let painter = canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let Some(region) = blur_region else { return };
                    let dest = *dest.borrow();
                    let dw = f32_of(dest.size.width);
                    let dh = f32_of(dest.size.height);
                    if dw <= 1.0 || dh <= 1.0 {
                        return;
                    }
                    let x = f32_of(dest.origin.x) + (region.x - crop.x) / crop.w.max(1e-6) * dw;
                    let y = f32_of(dest.origin.y) + (region.y - crop.y) / crop.h.max(1e-6) * dh;
                    let w = region.w / crop.w.max(1e-6) * dw;
                    let h = region.h / crop.h.max(1e-6) * dh;
                    let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
                    if region.shape == BlurShape::Rectangle {
                        window.paint_quad(quad(
                            Bounds {
                                origin: point(px(x), px(y)),
                                size: size(px(w), px(h)),
                            },
                            px(0.),
                            with_alpha(VIOLET, 0x0d),
                            px(0.),
                            rgba(0x00000000),
                            Default::default(),
                        ));
                        paint_gizmo_outline(window, &corners, true, with_alpha(VIOLET, 0x30), 4.0);
                        paint_gizmo_outline(window, &corners, true, with_alpha(VIOLET, 0xee), 1.2);
                    } else if w > 0.0 && h > 0.0 {
                        let (cx, cy, rx, ry) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
                        paint_gizmo_ellipse(window, cx, cy, rx, ry, with_alpha(VIOLET, 0x30), 4.0);
                        paint_gizmo_ellipse(window, cx, cy, rx, ry, with_alpha(VIOLET, 0xee), 1.2);
                    }
                    for corner in corners {
                        paint_gizmo_handle(window, corner, 9.5, VIOLET);
                    }
                    paint_gizmo_centre_dot(window, (x + w * 0.5, y + h * 0.5), VIOLET);
                },
            )
            .absolute()
            .left_0()
            .top_0()
            .size_full();
            let mask_layer = div()
                .id("blur-mask-layer")
                .absolute()
                .left_0()
                .top_0()
                .size_full()
                .child(painter);
            let mask_layer = if self.blur_draw_mode {
                mask_layer.cursor_crosshair()
            } else {
                mask_layer.cursor_move()
            };
            preview_container = preview_container.child(mask_layer.on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.begin_blur_drag(event, cx);
                }),
            ));
        }

        // Motion-tracking area: drawn on the camera while the Motion tab is open,
        // and always visible while drawing or picking a stick point. Regions and
        // stick points live in source space; the preview maps them through the
        // clip's fit and transform so they line up with the rendered pixels.
        let drag_region = self.motion_drag.map(|drag| MotionRegion {
            x: drag.start.0.min(drag.current.0),
            y: drag.start.1.min(drag.current.1),
            w: (drag.start.0 - drag.current.0).abs(),
            h: (drag.start.1 - drag.current.1).abs(),
        });
        let motion_overlay = self
            .primary_selection()
            .and_then(|id| self.project.clip(id))
            .map(|(_, clip)| {
                let at = self.displayed_frame_time();
                let sample = self.project.transform_for(clip, at);
                let motion_quad = clip.motion.as_ref().map(|motion| {
                    let offset = motion.offset_for_clip(clip, at);
                    let region = MotionRegion {
                        x: motion.region.x + offset.0,
                        y: motion.region.y + offset.1,
                        ..motion.region
                    };
                    motion_region_quad(
                        clip,
                        sample,
                        self.project.width,
                        self.project.height,
                        region,
                    )
                });
                let drag_quad = drag_region.map(|region| {
                    motion_region_quad(
                        clip,
                        sample,
                        self.project.width,
                        self.project.height,
                        region,
                    )
                });
                let stick = self.stick_point.map(|point| {
                    source_to_project_point(
                        clip,
                        sample,
                        self.project.width,
                        self.project.height,
                        point,
                    )
                });
                (motion_quad, drag_quad, stick)
            });
        let (motion_quad, drag_quad, stick_project) = motion_overlay.unwrap_or((None, None, None));
        let motion_active =
            self.motion_draw_mode || self.stick_pick || self.inspector_tab == InspectorTab::Motion;
        if motion_active {
            let dest = self.preview_dest.clone();
            let crop = self.project.crop.clamped();
            let painter = canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let dest = *dest.borrow();
                    let dw = f32_of(dest.size.width);
                    let dh = f32_of(dest.size.height);
                    if dw <= 1.0 || dh <= 1.0 {
                        return;
                    }
                    let to_screen = |p: (f32, f32)| {
                        (
                            f32_of(dest.origin.x) + (p.0 - crop.x) / crop.w.max(1e-6) * dw,
                            f32_of(dest.origin.y) + (p.1 - crop.y) / crop.h.max(1e-6) * dh,
                        )
                    };
                    let screen_quad = |quad: [(f32, f32); 4]| {
                        [
                            to_screen(quad[0]),
                            to_screen(quad[1]),
                            to_screen(quad[2]),
                            to_screen(quad[3]),
                        ]
                    };
                    let mut fill = |corners: &[(f32, f32); 4], color: u32| {
                        let min_x = corners.iter().map(|p| p.0).fold(f32::MAX, f32::min);
                        let min_y = corners.iter().map(|p| p.1).fold(f32::MAX, f32::min);
                        let max_x = corners.iter().map(|p| p.0).fold(f32::MIN, f32::max);
                        let max_y = corners.iter().map(|p| p.1).fold(f32::MIN, f32::max);
                        window.paint_quad(quad(
                            Bounds {
                                origin: point(px(min_x), px(min_y)),
                                size: size(
                                    px((max_x - min_x).max(0.0)),
                                    px((max_y - min_y).max(0.0)),
                                ),
                            },
                            px(0.),
                            with_alpha(color, 0x14),
                            px(0.),
                            rgba(0x00000000),
                            Default::default(),
                        ));
                    };
                    if let Some(quad) = drag_quad {
                        let corners = screen_quad(quad);
                        fill(&corners, GREEN);
                        paint_gizmo_outline(window, &corners, true, with_alpha(GREEN, 0x32), 4.0);
                        paint_gizmo_outline(window, &corners, true, with_alpha(GREEN, 0xee), 1.2);
                    } else if let Some(quad) = motion_quad {
                        let corners = screen_quad(quad);
                        fill(&corners, GREEN);
                        paint_gizmo_outline(window, &corners, true, with_alpha(GREEN, 0x30), 4.0);
                        paint_gizmo_outline(window, &corners, true, with_alpha(GREEN, 0xee), 1.2);
                        for corner in corners {
                            paint_gizmo_handle(window, corner, 9.5, GREEN);
                        }
                        let centre = (
                            corners.iter().map(|p| p.0).sum::<f32>() / 4.0,
                            corners.iter().map(|p| p.1).sum::<f32>() / 4.0,
                        );
                        paint_gizmo_centre_dot(window, centre, GREEN);
                    }
                    if let Some(marker) = stick_project {
                        let (x, y) = to_screen(marker);
                        let arm = 9.0;
                        let horizontal = [(x - arm, y), (x + arm, y)];
                        let vertical = [(x, y - arm), (x, y + arm)];
                        for line in [&horizontal, &vertical] {
                            paint_gizmo_outline(window, line, false, with_alpha(AMBER, 0x2c), 3.0);
                            paint_gizmo_outline(window, line, false, with_alpha(AMBER, 0xcc), 1.1);
                        }
                        paint_gizmo_handle(window, (x, y), 13.0, AMBER);
                    }
                },
            )
            .absolute()
            .left_0()
            .top_0()
            .size_full();
            let interactive = self.motion_draw_mode || self.stick_pick;
            let mut layer = div()
                .id("motion-layer")
                .absolute()
                .left_0()
                .top_0()
                .size_full()
                .child(painter);
            if interactive {
                layer = layer.cursor_crosshair().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        this.begin_motion_drag(event, cx);
                    }),
                );
            }
            preview_container = preview_container.child(layer);
        }

        let zoom_pct = format!("{:.0}%", self.preview_zoom * 100.0);
        let snap_active = self.gizmo_snap;
        let cull_active = self.project.cull_offscreen;
        let chip = || {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .h(px(24.))
                .px_2()
                .rounded_full()
                .bg(with_alpha(BG_STAGE, 0xcc))
                .border_1()
                .border_color(line_soft())
        };
        preview_container = preview_container.child(
            div()
                .absolute()
                .right(px(12.))
                .top(px(12.))
                .flex()
                .items_center()
                .gap_1()
                .child(
                    chip()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child(Icon::Move.el(12.).text_color(rgb(FAINT)))
                        .child(SharedString::from(zoom_pct)),
                )
                .child(
                    chip()
                        .id("preview-snap")
                        .tooltip(tooltip_for("Snap the transform gizmo to frame edges"))
                        .bg(if snap_active {
                            accent_soft()
                        } else {
                            with_alpha(BG_STAGE, 0xcc)
                        })
                        .border_color(if snap_active {
                            accent_line()
                        } else {
                            line_soft()
                        })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if snap_active { rgb(ACCENT) } else { rgb(MUTED) })
                        .hover(|style| style.bg(accent_soft()))
                        .child(Icon::Magnet.el(12.).text_color(if snap_active {
                            rgb(ACCENT)
                        } else {
                            rgb(FAINT)
                        }))
                        .child("Snap")
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.toggle_gizmo_snap(cx);
                        })),
                )
                .child(
                    chip()
                        .id("preview-cull")
                        .tooltip(tooltip_for(
                            "Skip layers that are completely outside the camera view",
                        ))
                        .bg(if cull_active {
                            accent_soft()
                        } else {
                            with_alpha(BG_STAGE, 0xcc)
                        })
                        .border_color(if cull_active {
                            accent_line()
                        } else {
                            line_soft()
                        })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if cull_active { rgb(ACCENT) } else { rgb(MUTED) })
                        .hover(|style| style.bg(accent_soft()))
                        .child(
                            (if cull_active { Icon::EyeOff } else { Icon::Eye })
                                .el(12.)
                                .text_color(if cull_active { rgb(ACCENT) } else { rgb(FAINT) }),
                        )
                        .child("Cull")
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.project.cull_offscreen = !this.project.cull_offscreen;
                            this.status = if this.project.cull_offscreen {
                                "Culling layers outside the camera view".to_string()
                            } else {
                                "Rendering all layers, even off-screen".to_string()
                            };
                            this.mark_dirty(cx, false);
                            this.request_preview(false);
                            cx.notify();
                        })),
                )
                .child(
                    chip()
                        .id("preview-bg")
                        .tooltip(tooltip_for(
                            "Composition background colour (also used on export)",
                        ))
                        .cursor_pointer()
                        .hover(|style| style.bg(ghost_hover()))
                        .child(
                            div()
                                .w(px(12.))
                                .h(px(12.))
                                .rounded_sm()
                                .bg(rgba(
                                    (self.project.background[0] as u32) << 24
                                        | (self.project.background[1] as u32) << 16
                                        | (self.project.background[2] as u32) << 8
                                        | self.project.background_alpha as u32,
                                ))
                                .border_1()
                                .border_color(rgba(0xffffff33)),
                        )
                        .child("BG")
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.open_color_picker(ColorTarget::Background, cx);
                        })),
                )
                .child(
                    chip()
                        .id("preview-reset")
                        .tooltip(tooltip_for("Reset the render view (100%, centred)"))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .hover(|style| style.bg(ghost_hover()))
                        .child(Icon::Rotate.el(12.).text_color(rgb(MUTED)))
                        .child("Reset")
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.preview_zoom = 1.0;
                            this.preview_pan = (0.0, 0.0);
                            this.status = "Render view reset".to_string();
                            cx.notify();
                        })),
                ),
        );

        if self.color_eyedropper {
            preview_container = preview_container.child(
                div()
                    .id("chroma-pick-layer")
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .cursor_crosshair()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            if this.pick_color_from_view(event.position, cx) {
                                cx.stop_propagation();
                            }
                        }),
                    ),
            );
        }

        if let Some(path) = self.pending_in_viewport() {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let stage = self.loading_stage(&path);
            let angle = self.spinner_phase as f32 * 0.55;
            preview_container = preview_container.child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(with_alpha(BG_STAGE, 0xdd))
                            .border_1()
                            .border_color(accent_line())
                            .shadow_lg()
                            .child(
                                Icon::Spinner
                                    .el(20.)
                                    .text_color(rgb(ACCENT))
                                    .with_transformation(Transformation::rotate(radians(angle))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(TEXT))
                                            .child(SharedString::from(name)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .child(SharedString::from(stage)),
                                    ),
                            ),
                    ),
            );
        }

        let time = timecode(self.playhead, self.project.fps);
        let duration = timecode(self.project.duration(), self.project.fps);
        let play_icon = if self.playing {
            Icon::Pause
        } else {
            Icon::Play
        };
        let play_tip = if self.playing {
            "Pause (Space)"
        } else {
            "Play (Space)"
        };

        let transport_button = |icon: Icon| {
            div()
                .w(px(28.))
                .h(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .text_color(rgb(MUTED))
                .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                .child(icon.el(15.))
        };

        let transport = div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .h(px(TRANSPORT_H))
            .bg(glass(0xE8))
            .border_t_1()
            .border_color(line_soft())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(28.))
                    .px_3()
                    .rounded_lg()
                    .bg(rgb(BG_STAGE))
                    .border_1()
                    .border_color(line_soft())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .child(SharedString::from(time)),
                    )
                    .child(div().text_xs().text_color(rgb(FAINT)).child("/"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(SharedString::from(duration)),
                    ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .p_1()
                    .rounded_full()
                    .bg(rgb(PANEL_2))
                    .border_1()
                    .border_color(line_soft())
                    .child(
                        transport_button(Icon::SkipStart)
                            .id("go-start")
                            .tooltip(tooltip_for("Go to start (Home)"))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.seek_to(0.0, cx);
                            })),
                    )
                    .child(
                        transport_button(Icon::StepBack)
                            .id("step-back")
                            .tooltip(tooltip_for("Back one second (←)"))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.step(-1.0, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("play")
                            .w(px(36.))
                            .h(px(36.))
                            .mx_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(rgb(ACCENT))
                            .cursor_pointer()
                            .tooltip(tooltip_for(play_tip))
                            .hover(|style| style.bg(rgb(ACCENT_HI)))
                            .child(play_icon.el(16.).text_color(rgb(INK)))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.toggle_play(cx);
                            })),
                    )
                    .child(
                        transport_button(Icon::StepForward)
                            .id("step-forward")
                            .tooltip(tooltip_for("Forward one second (→)"))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.step(1.0, cx);
                            })),
                    )
                    .child(
                        transport_button(Icon::SkipEnd)
                            .id("go-end")
                            .tooltip(tooltip_for("Go to end (End)"))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.seek_to(this.project.duration(), cx);
                            })),
                    ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child(Icon::Display.el(13.).text_color(rgb(MUTED)))
                    .child({
                        let (width, height) = self.project.output_size();
                        format!("{width}×{height}")
                    })
                    .child(div().w(px(2.)))
                    .child(Icon::Clock.el(13.).text_color(rgb(MUTED)))
                    .child(format!("{:.2} fps", self.project.fps))
                    .child(div().w(px(2.)))
                    .child(Icon::Layers.el(13.).text_color(rgb(MUTED)))
                    .child(format!("{} tracks", self.project.tracks.len())),
            );

        let meter_resize = div()
            .id("meter-resize")
            .w(px(1.))
            .h_full()
            .flex_none()
            .cursor_col_resize()
            .bg(line_soft())
            .hover(|style| style.bg(with_alpha(ACCENT, 0x99)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.meter_drag = Some((f32_of(event.position.x), this.meter_width));
                    cx.stop_propagation();
                    cx.notify();
                }),
            );

        let properties = self.clip_inspector(cx);
        let stage = div()
            .flex()
            .flex_1()
            .min_h(px(0.))
            .child(properties)
            .child(preview_container)
            .child(meter_resize)
            .child(self.audio_meter(cx));

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(200.))
            .mx_1()
            .mt_1()
            .rounded_xl()
            .overflow_hidden()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(line_soft())
            .child(tab)
            .child(stage)
            .child(transport)
            .into_any_element()
    }

    fn timeline_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tip = |text: &'static str| {
            move |_: &mut Window, cx: &mut App| -> AnyView {
                cx.new(|_| TipView {
                    text: SharedString::from(text),
                })
                .into()
            }
        };
        let tab = self.panel_header(
            DetachedPanel::Timeline,
            Some(format!("{} layers", self.project.tracks.len())),
            cx,
        );
        let geometry = self.geometry.clone();
        let duration = self.project.duration();
        let pps = self.pps;
        let scroll = self.scroll;

        // Ruler ticks: pick the finest "nice" step whose labels still fit,
        // then subdivide it into minor ticks and faint grid lines.
        const STEPS: [f64; 13] = [
            0.02, 0.05, 0.1, 0.2, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0,
        ];
        let step = STEPS
            .iter()
            .copied()
            .find(|candidate| *candidate * pps as f64 >= 58.0)
            .unwrap_or(60.0);
        let minor = step / 5.0;
        let mut ticks: Vec<AnyElement> = Vec::new();
        let max_t = (duration + 20.0).max(scroll as f64 + 60.0);
        let mut t = (scroll as f64 / step).floor() * step;
        let mut count = 0;
        while t <= max_t && count < 900 {
            let x = ((t as f32) - scroll) * pps;
            if x >= -40.0 && x <= 6000.0 {
                let index = (t / step).round() as i64;
                let major = index % 5 == 0;
                ticks.push(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(0.))
                        .w(px(1.))
                        .h(if major { px(15.) } else { px(8.) })
                        .bg(rgb(if major { RULER_MAJOR } else { LINE }))
                        .into_any_element(),
                );
                if major {
                    ticks.push(
                        div()
                            .absolute()
                            .left(px(x + 3.0))
                            .top(px(1.))
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(SharedString::from(short_duration(t)))
                            .into_any_element(),
                    );
                    ticks.push(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(0.))
                            .w(px(1.))
                            .h(px(4000.))
                            .bg(with_alpha(LINE, 0x40))
                            .into_any_element(),
                    );
                } else if minor * pps as f64 >= 4.0 {
                    ticks.push(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(0.))
                            .w(px(1.))
                            .h(px(4000.))
                            .bg(with_alpha(LINE, 0x16))
                            .into_any_element(),
                    );
                }
            }
            t += step;
            count += 1;
        }
        // Additional fine ruler lines for reads between labelled ticks.
        if minor * pps as f64 >= 6.0 {
            let mut t = (scroll as f64 / minor).floor() * minor;
            let mut count = 0;
            while t <= max_t && count < 3000 {
                let x = ((t as f32) - scroll) * pps;
                if x >= -10.0 && x <= 6000.0 && (t / step).fract().abs() > 0.001 {
                    ticks.push(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(4.))
                            .w(px(1.))
                            .h(px(4.))
                            .bg(with_alpha(MUTED, 0x55))
                            .into_any_element(),
                    );
                }
                t += minor;
                count += 1;
            }
        }

        // Track rows.
        let mut rows: Vec<AnyElement> = Vec::new();
        let selection = self.selection.clone();
        let missing_assets = self.missing_assets.clone();
        let thumbs = &self.thumbs;
        let filmstrips = &self.filmstrips;
        // Window-space span the lanes can actually show. Waveform columns
        // outside it are clipped by the viewport, so painting them is pure
        // waste: zoomed in, a clip can be thousands of pixels wide. Before the
        // first layout pass the viewport is unknown, so the full span is used
        // and nothing is skipped.
        let visible_span = {
            let geometry = self.geometry.borrow();
            let width = f32_of(geometry.view.size.width);
            if width <= 1.0 {
                (f32::MIN, f32::MAX)
            } else {
                (
                    f32_of(geometry.view.origin.x) + HEADER_W,
                    f32_of(geometry.view.origin.x) + width,
                )
            }
        };
        let mut row_elements: Vec<(usize, AnyElement)> = Vec::new();
        // Audio that is still being processed cannot be heard yet: those clips
        // are greyed out so it is obvious why playback is paused.
        let audio_blocked = self.pending_audio();
        for (index, track) in self.project.tracks.iter().enumerate() {
            let track_id = track.id;
            let kind = track.kind;
            let muted = track.muted;
            let hidden = track.hidden;
            let solo = track.solo;
            let locked = track.locked;
            let name = track.name.clone();
            let is_audio = kind == TrackKind::Audio;

            let kind_icon = if is_audio { Icon::Music } else { Icon::Movie };
            let kind_tint = if is_audio { GREEN } else { ACCENT };
            let toggle = |id: (&'static str, usize), icon: Icon, active: bool, tint: u32| {
                div()
                    .id(id)
                    .w(px(21.))
                    .h(px(21.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_sm()
                    .bg(if active {
                        with_alpha(tint, 0x24)
                    } else {
                        rgba(0x00000000)
                    })
                    .cursor_pointer()
                    .hover(move |style| style.bg(with_alpha(tint, 0x1c)))
                    .child(
                        icon.el(13.)
                            .text_color(if active { rgb(tint) } else { rgb(MUTED) }),
                    )
            };

            let header = div()
                .w(px(HEADER_W))
                .h(px(ROW_H))
                .flex()
                .flex_col()
                .justify_center()
                .gap_1()
                .px_3()
                .bg(if is_audio {
                    with_alpha(GREEN, 0x07)
                } else {
                    with_alpha(PANEL_2, 0xd0)
                })
                .border_b_1()
                .border_r_1()
                .border_color(line_soft())
                .flex_none()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .w(px(22.))
                                .h(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .bg(with_alpha(kind_tint, 0x1a))
                                .child(kind_icon.el(13.).text_color(rgb(kind_tint))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT))
                                        .truncate()
                                        .child(SharedString::from(name)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if locked { rgb(AMBER) } else { rgb(FAINT) })
                                        .child(if locked {
                                            "locked"
                                        } else if is_audio {
                                            "audio"
                                        } else {
                                            "video"
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .id(("remove-track", track_id as usize))
                                .w(px(20.))
                                .h(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .cursor_pointer()
                                .tooltip(tip("Remove track"))
                                .text_color(rgb(FAINT))
                                .hover(|style| {
                                    style.bg(with_alpha(DANGER, 0x20)).text_color(rgb(DANGER))
                                })
                                .child(Icon::Close.el(12.))
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.stop_playback();
                                    this.push_undo();
                                    this.project.remove_track(track_id);
                                    this.prune_selection();
                                    this.release_unused_media();
                                    this.mark_dirty(cx, true);
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(
                            toggle(("solo", track_id as usize), Icon::Solo, solo, ACCENT)
                                .tooltip(tip("Solo track"))
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    if let Some(track) =
                                        this.project.tracks.iter_mut().find(|t| t.id == track_id)
                                    {
                                        track.solo = !track.solo;
                                    }
                                    this.mark_dirty(cx, true);
                                })),
                        )
                        .child(
                            toggle(
                                ("lock", track_id as usize),
                                if locked { Icon::Lock } else { Icon::Unlock },
                                locked,
                                AMBER,
                            )
                            .tooltip(tip("Lock track"))
                            .on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    let mut now_locked = false;
                                    if let Some(track) =
                                        this.project.tracks.iter_mut().find(|t| t.id == track_id)
                                    {
                                        track.locked = !track.locked;
                                        now_locked = track.locked;
                                    }
                                    if now_locked {
                                        this.selection.retain(|selected| {
                                            this.project
                                                .find_track_for_clip(*selected)
                                                .map(|id| id != track_id)
                                                .unwrap_or(false)
                                        });
                                    }
                                    this.persist();
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            toggle(("mute", track_id as usize), Icon::Mute, muted, DANGER)
                                .tooltip(tip("Mute track"))
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    if let Some(track) =
                                        this.project.tracks.iter_mut().find(|t| t.id == track_id)
                                    {
                                        track.muted = !track.muted;
                                    }
                                    this.mark_dirty(cx, true);
                                })),
                        )
                        .child(
                            toggle(
                                ("hide", track_id as usize),
                                if hidden { Icon::EyeOff } else { Icon::Eye },
                                hidden,
                                DANGER,
                            )
                            .tooltip(tip("Hide track"))
                            .on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    if let Some(track) =
                                        this.project.tracks.iter_mut().find(|t| t.id == track_id)
                                    {
                                        track.hidden = !track.hidden;
                                    }
                                    this.mark_dirty(cx, true);
                                },
                            )),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(FAINT))
                                .child(format!("{}", track.clips.len())),
                        ),
                );

            let mut lane = div()
                .relative()
                .flex_1()
                .h(px(ROW_H))
                .bg(rgb(if index % 2 == 0 { ROW_EVEN } else { ROW_ODD }))
                .border_b_1()
                .border_color(line_soft())
                .overflow_hidden();

            if index == 0 {
                let geometry = geometry.clone();
                lane = lane.child(
                    canvas(
                        move |bounds, _, _| {
                            geometry.borrow_mut().lanes = bounds;
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full(),
                );
            }
            lane = lane.on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.stop_playback();
                    let additive = event.modifiers.control || event.modifiers.platform;
                    if !additive {
                        this.selection.clear();
                    }
                    if !this.key_tool {
                        this.selected_keys.clear();
                    }
                    this.inspector_dropdown = None;
                    this.context_menu = None;
                    this.key_menu = None;
                    let time = this.time_at(event.position.x).max(0.0);
                    let content_y = this.lane_content_y(f32_of(event.position.y));
                    this.marquee = Some(Marquee {
                        start: (time, content_y),
                        current: (time, content_y),
                        pointer: (f32_of(event.position.x), f32_of(event.position.y)),
                        pressed_at: (f32_of(event.position.x), f32_of(event.position.y)),
                        additive,
                        moved: false,
                        start_time: time.clamp(0.0, this.project.duration()),
                        keys: this.key_tool,
                    });
                    cx.notify();
                }),
            );

            let mut clip_elements: Vec<AnyElement> = Vec::new();
            for clip in &track.clips {
                let selected = selection.contains(&clip.id);
                let left = ((clip.start as f32) - scroll) * pps;
                let width = (clip.duration as f32 * pps).max(6.0);
                if left + width < -20.0 || left > 6000.0 {
                    continue;
                }
                let clip_id = clip.id;
                let clip_start = clip.start;
                let clip_width = width;
                let clip_locked = locked;
                // Assets that are still being probed/cached are drawn washed
                // out; a missing source gets its own red body so a broken clip
                // is obvious even before a probe has had time to fail.
                let pending =
                    self.pending_assets.contains(&clip.path) || (audio_blocked && clip.has_audio);
                let missing = missing_assets.contains(&clip.path);
                let tracking_motion = self.motion_tracking.contains_key(&clip.id);
                let base_color = if missing {
                    MISSING_CLIP
                } else {
                    match clip.kind {
                        MediaKind::Video => VIDEO_CLIP,
                        MediaKind::Audio => WAVE_BG,
                        MediaKind::Image => IMAGE_CLIP,
                    }
                };
                let tint = if missing {
                    DANGER
                } else {
                    match clip.kind {
                        MediaKind::Video => CYAN,
                        MediaKind::Audio => GREEN,
                        MediaKind::Image => AMBER,
                    }
                };
                let (base_color, tint) = if pending && !missing {
                    (grayed(base_color), grayed(tint))
                } else {
                    (base_color, tint)
                };
                // Video clips with audio get a bottom waveform band, so keep
                // the name badge at the top where it does not cover it.
                let label_at_top = !is_audio && clip.kind == MediaKind::Video && clip.has_audio;

                let mut clip_el = div()
                    .id(("clip", clip.id as usize))
                    .absolute()
                    .left(px(left))
                    .top(px(4.))
                    .w(px(width))
                    .h(px(ROW_H - 10.))
                    .rounded_lg()
                    .bg(rgb(base_color))
                    .border_1()
                    .border_color(if selected {
                        accent_line()
                    } else if missing {
                        with_alpha(DANGER, 0xcc)
                    } else {
                        with_alpha(LINE, 0xc0)
                    })
                    .when(selected, |el| el.shadow_sm())
                    .overflow_hidden()
                    .cursor_grab()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            if clip_locked {
                                cx.stop_propagation();
                                return;
                            }
                            let additive = event.modifiers.control || event.modifiers.platform;
                            if additive {
                                this.toggle_selected(clip_id);
                                this.inspector_dropdown = None;
                                cx.stop_propagation();
                                cx.notify();
                                return;
                            }
                            let geom_left = f32_of(this.geometry.borrow().lanes.origin.x);
                            let rel = f32_of(event.position.x)
                                - geom_left
                                - (clip_start as f32 - this.scroll) * this.pps;
                            let kind = if rel < 7.0 {
                                DragKind::TrimLeft
                            } else if rel > clip_width - 7.0 {
                                DragKind::TrimRight
                            } else {
                                DragKind::Move
                            };
                            if !this.is_selected(clip_id) {
                                this.select_only(clip_id);
                            }
                            this.selected_keys.clear();
                            this.inspector_dropdown = None;
                            this.begin_drag(event, Some(clip_id), kind, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            if clip_locked {
                                cx.stop_propagation();
                                return;
                            }
                            if !this.is_selected(clip_id) {
                                this.select_only(clip_id);
                            }
                            this.selected_keys.clear();
                            this.inspector_dropdown = None;
                            this.context_menu = Some(ContextMenu {
                                clip: clip_id,
                                x: f32_of(event.position.x),
                                y: (f32_of(event.position.y) - 44.0).max(0.0),
                            });
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    );

                if is_audio {
                    // Stereo waveform for audio clips (including audio pulled
                    // from video files), styled after Audacity's track view:
                    // mirrored min/max envelope, brighter RMS core and a
                    // centre axis for each channel.
                    if let Some(peaks) = self.assets.peaks(&clip.path) {
                        let source_in = clip.source_in;
                        let duration = clip.duration;
                        let speed = clip.speed();
                        let repeat = clip.repeat;
                        let source_duration = clip.source_duration;
                        clip_el = clip_el.child(
                            canvas(
                                |_, _, _| {},
                                move |bounds, _, window, _| {
                                    let bw = f32::from(bounds.size.width);
                                    let bh = f32::from(bounds.size.height);
                                    if bw < 1.0
                                        || bh < 1.0
                                        || duration <= 0.0
                                        || peaks.bin_secs <= 0.0
                                    {
                                        return;
                                    }
                                    let ox = f32::from(bounds.origin.x);
                                    let oy = f32::from(bounds.origin.y);
                                    let pad = 2.0f32;
                                    let usable = (bh - pad * 2.0).max(4.0);

                                    // Source time for a pixel, honouring speed
                                    // and looped clips.
                                    let source_at = |x: f32| -> f64 {
                                        let elapsed = ((x / bw) as f64) * duration;
                                        let source = source_in + elapsed * speed as f64;
                                        if repeat && source_duration > 0.001 {
                                            source.rem_euclid(source_duration)
                                        } else {
                                            source
                                        }
                                    };
                                    let bin_at = |x: f32| -> usize {
                                        ((source_at(x) / peaks.bin_secs).max(0.0)) as usize
                                    };

                                    let stereo = peaks.stereo;

                                    let mut paint =
                                        |x: f32, y: f32, w: f32, h: f32, color: gpui::Rgba| {
                                            if h <= 0.2 || w <= 0.0 {
                                                return;
                                            }
                                            window.paint_quad(quad(
                                                Bounds {
                                                    origin: point(px(x), px(y)),
                                                    size: size(px(w), px(h)),
                                                },
                                                px(0.),
                                                color,
                                                px(0.),
                                                rgba(0x00000000),
                                                Default::default(),
                                            ));
                                        };

                                    let lanes = if stereo { 2usize } else { 1 };
                                    let lane_h = usable / lanes as f32;
                                    let amp = (lane_h * 0.5 - 1.5).max(1.0);
                                    // Only the columns the lanes viewport can
                                    // show; everything else is clipped anyway.
                                    let x_hi = (visible_span.1 - ox).min(bw);
                                    let x_lo = (visible_span.0 - ox).max(0.0).ceil();

                                    for lane in 0..lanes {
                                        let center = oy + pad + lane_h * (lane as f32 + 0.5);
                                        let data =
                                            if lane == 0 { &peaks.left } else { &peaks.right };
                                        // Audacity keeps a quiet axis through
                                        // silent passages.
                                        paint(ox, center, bw, 1.0, with_alpha(WAVE_AXIS, 0xff));

                                        let mut x = x_lo;
                                        while x < x_hi {
                                            let start = bin_at(x);
                                            let end = bin_at(x + 1.0).max(start + 1);
                                            let mut lo = 0.0f32;
                                            let mut hi = 0.0f32;
                                            let mut rms = 0.0f32;
                                            for index in start..end {
                                                if let Some(bin) = data.get(index) {
                                                    lo = lo.min(bin.min_f32());
                                                    hi = hi.max(bin.max_f32());
                                                    rms = rms.max(bin.rms_f32());
                                                }
                                            }
                                            // Peak silhouette: min/max span
                                            // centred on the channel axis.
                                            let peak_h = ((hi - lo) * amp).max(0.0);
                                            if peak_h > 0.3 {
                                                paint(
                                                    ox + x,
                                                    center + lo * amp,
                                                    1.0,
                                                    peak_h,
                                                    with_alpha(WAVE_PEAK, 0xff),
                                                );
                                            }
                                            // RMS core reads brighter, like
                                            // Audacity's inner waveform band.
                                            let rms_h = (rms * amp * 2.0).max(0.0);
                                            if rms_h > 0.3 {
                                                paint(
                                                    ox + x,
                                                    center - rms * amp,
                                                    1.0,
                                                    rms_h,
                                                    with_alpha(WAVE_RMS, 0xdd),
                                                );
                                            }
                                            x += 1.0;
                                        }
                                    }

                                    if stereo {
                                        let mid = oy + pad + lane_h;
                                        paint(ox, mid, bw, 1.0, with_alpha(WAVE_AXIS, 0xaa));
                                    }
                                },
                            )
                            .absolute()
                            .left_0()
                            .top_0()
                            .size_full(),
                        );
                    }
                } else if clip.kind == MediaKind::Video
                    && filmstrips
                        .get(&clip.path)
                        .is_some_and(|strip| !strip.is_empty())
                {
                    // Each tile samples the source time it covers, so the strip
                    // roughly follows the footage instead of repeating one frame.
                    let strip = filmstrips.get(&clip.path).expect("filmstrip");
                    let tile_w = ((ROW_H - 10.0) * 16.0 / 9.0).max(40.0);
                    let tiles = ((width / tile_w).ceil() as usize).clamp(1, 64);
                    let mut filmstrip = div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(width))
                        .flex()
                        .overflow_hidden();
                    for index in 0..tiles {
                        let elapsed =
                            ((index as f32 * tile_w / width.max(1.0)) as f64) * clip.duration;
                        let source = clip.source_time(elapsed);
                        let frame_index = if clip.source_duration > 0.001 {
                            ((source / clip.source_duration) * strip.len() as f64).floor()
                        } else {
                            index as f64
                        } as isize;
                        let frame_index = frame_index.clamp(0, strip.len() as isize - 1) as usize;
                        filmstrip = filmstrip.child(
                            div().w(px(tile_w)).h_full().flex_none().child(
                                img(ImageSource::Render(strip[frame_index].clone()))
                                    .object_fit(ObjectFit::Cover)
                                    .size_full(),
                            ),
                        );
                    }
                    clip_el = clip_el.child(filmstrip);
                } else if let Some(thumb) = thumbs.get(&clip.path) {
                    if clip.kind == MediaKind::Video {
                        // Repeated thumbnails read as a filmstrip along the clip.
                        let tiles = ((width / 70.0).ceil() as usize).clamp(1, 40);
                        let mut strip = div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(width))
                            .flex()
                            .overflow_hidden();
                        for _ in 0..tiles {
                            strip = strip.child(
                                div().w(px(64.)).h_full().flex_none().child(
                                    img(ImageSource::Render(thumb.clone()))
                                        .object_fit(ObjectFit::Cover)
                                        .size_full(),
                                ),
                            );
                        }
                        clip_el = clip_el.child(strip);
                    } else {
                        clip_el = clip_el.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(width))
                                .child(
                                    img(ImageSource::Render(thumb.clone()))
                                        .object_fit(ObjectFit::Cover)
                                        .size_full(),
                                ),
                        );
                    }
                }
                if !is_audio && clip.kind == MediaKind::Video && clip.has_audio {
                    if let Some(peaks) = self.assets.peaks(&clip.path) {
                        let source_in = clip.source_in;
                        let duration = clip.duration;
                        let speed = clip.speed();
                        let repeat = clip.repeat;
                        let source_duration = clip.source_duration;
                        clip_el = clip_el.child(
                            canvas(
                                |_, _, _| {},
                                move |bounds, _, window, _| {
                                    paint_video_waveform(
                                        window,
                                        bounds,
                                        &peaks,
                                        source_in,
                                        duration,
                                        speed,
                                        repeat,
                                        source_duration,
                                        visible_span,
                                    );
                                },
                            )
                            .absolute()
                            .left_0()
                            .top_0()
                            .size_full(),
                        );
                    }
                }
                clip_el = clip_el
                    .when(missing, |el| {
                        // A cached filmstrip or waveform can outlive its file;
                        // wash it out so the red "missing" state always reads.
                        el.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .size_full()
                                .bg(with_alpha(MISSING_CLIP, 0xcc)),
                        )
                    })
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(rgb(tint).opacity(0.7)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(6.0))
                            .right(px(4.))
                            .when(label_at_top, |el| el.top(px(3.)))
                            .when(!label_at_top, |el| el.bottom(px(3.)))
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .px_1()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .rounded_sm()
                                    .bg(with_alpha(BG_STAGE, 0xB8))
                                    .text_xs()
                                    .text_color(rgb(tint))
                                    .when(missing, |el| {
                                        el.child(Icon::Warning.el(10.).text_color(rgb(DANGER)))
                                    })
                                    .child(div().truncate().child(SharedString::from(
                                        if missing {
                                            format!("Missing · {}", clip.name)
                                        } else {
                                            clip.name.clone()
                                        },
                                    ))),
                            ),
                    );
                let key_count = clip.keys.len();
                let marker_elements: Vec<AnyElement> = clip
                    .keys
                    .iter()
                    .enumerate()
                    .map(|(key_index, key)| {
                        let key_abs = clip_start + key.t;
                        let selected_key = self.selected_keys.contains(&(clip_id, key_index));
                        let marker_left =
                            (key.t as f32 * pps - 7.0).clamp(0.0, (clip_width - 14.0).max(0.0));
                        div()
                            .id(("clip-key", clip_id as usize * 1000 + key_index))
                            .absolute()
                            .left(px(marker_left))
                            .top(px(1.0))
                            .w(px(14.0))
                            .h(px(14.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .bg(if selected_key {
                                with_alpha(ACCENT, 0x3a)
                            } else {
                                with_alpha(BG_STAGE, 0xf2)
                            })
                            .border_1()
                            .border_color(if selected_key {
                                rgb(ACCENT_HI)
                            } else {
                                with_alpha(VIOLET, 0xcc)
                            })
                            .shadow_sm()
                            .cursor_pointer()
                            .hover(|style| {
                                style
                                    .bg(with_alpha(ACCENT, 0x44))
                                    .border_color(rgb(ACCENT_HI))
                            })
                            .child(Icon::Keyframe.el(10.).text_color(if selected_key {
                                rgb(ACCENT_HI)
                            } else {
                                rgb(VIOLET)
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    let additive =
                                        event.modifiers.control || event.modifiers.platform;
                                    if this.key_tool {
                                        if !additive && !this.is_selected(clip_id) {
                                            this.select_only(clip_id);
                                        }
                                        let grab = this.time_at(event.position.x);
                                        this.begin_key_drag(clip_id, key_index, grab, additive, cx);
                                    } else {
                                        if additive {
                                            this.toggle_selected(clip_id);
                                            this.selected_keys.clear();
                                            cx.stop_propagation();
                                            cx.notify();
                                            return;
                                        }
                                        this.stop_playback();
                                        if !this.is_selected(clip_id) {
                                            this.select_only(clip_id);
                                        }
                                        this.selected_keys.clear();
                                        this.selected_keys.push((clip_id, key_index));
                                        this.playhead =
                                            key_abs.clamp(0.0, this.project.duration().max(0.0));
                                        this.reveal_playhead();
                                        this.request_preview(false);
                                        cx.stop_propagation();
                                        cx.notify();
                                    }
                                }),
                            )
                            .into_any_element()
                    })
                    .collect();
                clip_el = clip_el.children(marker_elements).child(
                    div()
                        .id(("clip-keys", clip_id as usize))
                        .absolute()
                        .right(px(30.0))
                        .top(px(1.0))
                        .h(px(18.0))
                        .px(px(5.0))
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .bg(with_alpha(BG_STAGE, 0xf2))
                        .border_1()
                        .border_color(with_alpha(VIOLET, 0xbb))
                        .shadow_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(ACCENT_HI))
                        .tooltip(tip("Show keyframes"))
                        .hover(|style| style.bg(accent_soft()).border_color(accent_line()))
                        .child(Icon::Keyframe.el(11.).text_color(rgb(VIOLET)))
                        .child(format!("{key_count}"))
                        .child(Icon::ChevronDown.el(9.).text_color(rgb(MUTED)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                let additive = event.modifiers.control || event.modifiers.platform;
                                if additive && !this.key_tool {
                                    this.toggle_selected(clip_id);
                                    this.selected_keys.clear();
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                this.key_menu = Some(KeyMenu {
                                    clip: clip_id,
                                    x: f32_of(event.position.x),
                                    y: (f32_of(event.position.y) - 44.0).max(0.0),
                                });
                                this.context_menu = None;
                                this.inspector_dropdown = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                );
                if clip.repeat {
                    clip_el = clip_el.child(
                        div()
                            .absolute()
                            .right(px(20.))
                            .top(px(3.))
                            .child(Icon::Loop.el(11.).text_color(rgb(VIOLET))),
                    );
                }
                if pending {
                    let angle = self.spinner_phase as f32 * 0.55;
                    // Neutral scrim grays out the thumbnail, filmstrip and
                    // waveform underneath; it is removed together with the
                    // spinner once the asset is cached.
                    clip_el = clip_el
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .size_full()
                                .bg(with_alpha(PANEL_2, 0xb4)),
                        )
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::SpinnerQuarter
                                        .el(14.)
                                        .text_color(rgb(MUTED))
                                        .with_transformation(Transformation::rotate(radians(
                                            angle,
                                        ))),
                                ),
                        );
                }
                if tracking_motion {
                    let angle = self.spinner_phase as f32 * 0.55;
                    clip_el = clip_el
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .size_full()
                                .bg(with_alpha(PANEL_2, 0x74)),
                        )
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::SpinnerQuarter
                                        .el(14.)
                                        .text_color(rgb(GREEN))
                                        .with_transformation(Transformation::rotate(radians(
                                            angle,
                                        ))),
                                ),
                        );
                }
                // Obvious trim handles.
                let handle_bg = if selected {
                    with_alpha(ACCENT, 0x99)
                } else {
                    with_alpha(ACCENT, 0x44)
                };
                let handle_line = if selected {
                    with_alpha(TEXT, 0xcc)
                } else {
                    with_alpha(ACCENT_HI, 0x88)
                };
                clip_el = clip_el
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(7.))
                            .rounded_l_lg()
                            .cursor_col_resize()
                            .bg(handle_bg)
                            .child(
                                div()
                                    .absolute()
                                    .left(px(3.))
                                    .top(px(6.))
                                    .bottom(px(6.))
                                    .w(px(1.))
                                    .bg(handle_line),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .right_0()
                            .top_0()
                            .bottom_0()
                            .w(px(7.))
                            .rounded_r_lg()
                            .cursor_col_resize()
                            .bg(handle_bg)
                            .child(
                                div()
                                    .absolute()
                                    .right(px(3.))
                                    .top(px(6.))
                                    .bottom(px(6.))
                                    .w(px(1.))
                                    .bg(handle_line),
                            ),
                    );
                clip_elements.push(clip_el.into_any_element());
            }

            if let Some(drop) = &self.drop_preview {
                if drop.track == index {
                    lane = lane.child(
                        div()
                            .absolute()
                            .left(px(((drop.time as f32) - scroll) * pps))
                            .top(px(4.))
                            .w(px(150.))
                            .h(px(ROW_H - 10.))
                            .rounded_md()
                            .bg(accent_soft())
                            .border_1()
                            .border_dashed()
                            .border_color(with_alpha(ACCENT, 0xcc))
                            .flex()
                            .items_center()
                            .px_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .truncate()
                                    .child(SharedString::from(drop.name.clone())),
                            ),
                    );
                }
            }
            lane = lane.children(clip_elements);
            row_elements.push((
                index,
                div()
                    .flex()
                    .flex_none()
                    .child(header)
                    .child(lane)
                    .into_any_element(),
            ));
        }
        for (_, row) in row_elements {
            rows.push(row);
        }

        let ruler_hit = div()
            .relative()
            .flex_1()
            .h(px(RULER_H))
            .bg(ghost())
            .border_b_1()
            .border_color(line())
            .overflow_hidden()
            .children(ticks)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.stop_playback();
                    this.playhead = this
                        .time_at(event.position.x)
                        .clamp(0.0, this.project.duration());
                    this.begin_drag(event, None, DragKind::Scrub, cx);
                }),
            );

        let footer_height = 48.0f32;
        let content_height = self.project.tracks.len() as f32 * ROW_H + footer_height;
        // Use the measured lanes height so the thumb matches the real
        // viewport even after window/layout changes.
        let view_height = self.lanes_view_height();
        let max_vscroll = (content_height - view_height).max(0.0);
        self.vscroll = self.vscroll.clamp(0.0, max_vscroll);
        let thumb_height = if content_height > 0.0 {
            (view_height / content_height * view_height).clamp(26.0, view_height)
        } else {
            view_height
        };
        let thumb_top = if max_vscroll > 0.0 {
            (self.vscroll / max_vscroll) * (view_height - thumb_height)
        } else {
            0.0
        };
        let vscroll_dragging = self.vscroll_drag.is_some();

        let footer = div()
            .flex()
            .flex_none()
            .h(px(footer_height))
            .w_full()
            .bg(with_alpha(PANEL, 0xff))
            .border_b_1()
            .border_color(line_soft())
            .child(
                div()
                    .w(px(HEADER_W))
                    .h_full()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .px_2()
                    .border_r_1()
                    .border_color(line_soft())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(Icon::Layers.el(11.).text_color(rgb(FAINT)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(format!("{} layers", self.project.tracks.len())),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(FAINT)).child("add below")),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .child(
                        div()
                            .id("footer-add-video")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(accent_soft())
                            .border_1()
                            .border_color(with_alpha(ACCENT, 0x55))
                            .cursor_pointer()
                            .tooltip(tip("Add a video track below the stack"))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .hover(|style| style.bg(with_alpha(ACCENT, 0x22)))
                            .child(Icon::Movie.el(13.).text_color(rgb(ACCENT)))
                            .child("Video track")
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let name = this.project.default_track_name(TrackKind::Video);
                                let id = this.project.add_track(TrackKind::Video, &name);
                                let index = this.project.track_index(id).unwrap_or(0);
                                let content = this.project.tracks.len() as f32 * ROW_H + 48.0;
                                let view = this.lanes_view_height();
                                let max = (content - view).max(0.0);
                                this.vscroll = (index as f32 * ROW_H - 12.0).clamp(0.0, max);
                                this.mark_dirty(cx, true);
                            })),
                    )
                    .child(
                        div()
                            .id("footer-add-audio")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(ghost())
                            .border_1()
                            .border_color(line_soft())
                            .cursor_pointer()
                            .tooltip(tip("Add an audio track below the stack"))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::Music.el(13.).text_color(rgb(GREEN)))
                            .child("Audio track")
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let name = this.project.default_track_name(TrackKind::Audio);
                                let id = this.project.add_track(TrackKind::Audio, &name);
                                let index = this.project.track_index(id).unwrap_or(0);
                                let content = this.project.tracks.len() as f32 * ROW_H + 48.0;
                                let view = this.lanes_view_height();
                                let max = (content - view).max(0.0);
                                this.vscroll = (index as f32 * ROW_H - 12.0).clamp(0.0, max);
                                this.mark_dirty(cx, true);
                            })),
                    ),
            );

        let geometry_canvas = {
            let geometry = geometry.clone();
            div().absolute().left_0().top_0().size_full().child(canvas(
                move |bounds, window, _| {
                    let mut geom = geometry.borrow_mut();
                    if geom.view.origin != bounds.origin || geom.view.size != bounds.size {
                        geom.view = bounds;
                        // Paint-time code (waveform clipping, scrub geometry)
                        // needs a measured viewport; refresh once it is known.
                        window.refresh();
                    }
                },
                |_, _, _, _| {},
            ))
        };

        let scroll_thumb = div()
            .id("timeline-vscroll-thumb")
            .absolute()
            .right(px(2.))
            .top(px(thumb_top))
            .w(px(7.))
            .h(px(thumb_height))
            .rounded_full()
            .bg(if vscroll_dragging {
                rgb(ACCENT)
            } else {
                with_alpha(MUTED, 0xaa)
            })
            .cursor_grab()
            .hover(|style| style.bg(with_alpha(ACCENT, 0xcc)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if max_vscroll > 0.0 {
                        let view_y = f32_of(this.geometry.borrow().view.origin.y);
                        let grab = f32_of(event.position.y) - view_y - thumb_top;
                        this.vscroll_drag = Some(grab.clamp(0.0, thumb_height));
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            );

        let view_w = self.timeline_view_width();
        // The horizontal bar is inset by the 9px vertical gutter.
        let track_w = (view_w - 9.0).max(1.0);
        let content_secs = (duration + 2.0).max(scroll as f64 + view_w as f64 / pps as f64);
        let content_w = (content_secs as f32 * pps).max(view_w);
        let max_scroll_secs = ((content_w - view_w) / pps.max(1.0)).max(0.0);
        let hthumb_w = (track_w / content_w * track_w).clamp(40.0, track_w);
        let hthumb_left = if max_scroll_secs > 0.0 {
            (self.scroll / max_scroll_secs).clamp(0.0, 1.0) * (track_w - hthumb_w)
        } else {
            0.0
        };
        let hscroll_bar = div()
            .absolute()
            .left(px(HEADER_W))
            .right(px(9.))
            .bottom(px(0.))
            .h(px(9.))
            .overflow_hidden()
            .bg(with_alpha(BG, 0xb0))
            .when(content_w > view_w + 1.0, |el| {
                el.child(
                    div()
                        .id("timeline-hscroll-thumb")
                        .absolute()
                        .left(px(hthumb_left))
                        .top(px(2.))
                        .h(px(5.))
                        .w(px(hthumb_w))
                        .rounded_full()
                        .bg(with_alpha(MUTED, 0xcc))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(ACCENT)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                this.hscroll_drag = Some(f32_of(event.position.x));
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
            });

        let marquee_overlay = if let Some(marquee) = self.marquee {
            if marquee.moved {
                // Content space back to view space: the box scrolls with the
                // media and is clipped by the lanes viewport.
                let pps = self.pps.max(1.0) as f64;
                let to_x = |t: f64| ((t - self.scroll as f64) * pps) as f32 + HEADER_W;
                let x0 = to_x(marquee.start.0.min(marquee.current.0)).max(HEADER_W);
                let x1 = to_x(marquee.start.0.max(marquee.current.0)).max(HEADER_W);
                let y0 = marquee.start.1.min(marquee.current.1) - self.vscroll;
                let y1 = marquee.start.1.max(marquee.current.1) - self.vscroll;
                div()
                    .absolute()
                    .left(px(x0))
                    .top(px(y0))
                    .w(px((x1 - x0).max(1.0)))
                    .h(px((y1 - y0).max(1.0)))
                    .rounded_sm()
                    .bg(with_alpha(ACCENT, 0x18))
                    .border_1()
                    .border_color(with_alpha(ACCENT, 0xcc))
                    .into_any_element()
            } else {
                div().into_any_element()
            }
        } else {
            div().into_any_element()
        };

        let lanes_region = div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(-self.vscroll))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .child(footer),
            )
            .child(marquee_overlay)
            .child(geometry_canvas)
            .child(hscroll_bar)
            .child(
                div()
                    .absolute()
                    .right(px(0.))
                    .top_0()
                    .bottom_0()
                    .w(px(9.))
                    .bg(with_alpha(BG, 0x88)),
            )
            .child(scroll_thumb);

        let playhead_x = HEADER_W + (self.playhead as f32 - scroll) * pps;
        let playhead = div()
            .absolute()
            .left(px(playhead_x - 5.0))
            .top_0()
            .bottom_0()
            .w(px(10.0))
            .bg(with_alpha(ACCENT, 0x14))
            .when(playhead_x >= HEADER_W, |el| {
                el.child(
                    div()
                        .absolute()
                        .left(px(4.5))
                        .top(px(4.))
                        .bottom_0()
                        .w(px(1.))
                        .bg(rgb(ACCENT)),
                )
            });

        let playhead_label = if playhead_x >= HEADER_W {
            let label_left = (playhead_x - 36.0).max(HEADER_W + 1.0);
            div()
                .absolute()
                .left(px(label_left))
                .top(px(2.))
                .px_1p5()
                .py(px(1.))
                .rounded_md()
                .bg(rgb(ACCENT))
                .shadow_sm()
                .text_xs()
                .text_color(rgb(INK))
                .child(SharedString::from(timecode(
                    self.playhead,
                    self.project.fps,
                )))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let tracks_column = div()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .child(
                div()
                    .flex()
                    .h(px(RULER_H))
                    .child(
                        div()
                            .w(px(HEADER_W))
                            .h(px(RULER_H))
                            .flex_none()
                            .bg(ghost())
                            .border_b_1()
                            .border_r_1()
                            .border_color(line_soft())
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_3()
                            .child(Icon::Clock.el(12.).text_color(rgb(FAINT)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(timecode(self.playhead, self.project.fps)),
                            ),
                    )
                    .child(ruler_hit),
            )
            .child(lanes_region);

        let tb_undo = self
            .icon_button(Icon::Undo, false)
            .id("tl-undo")
            .tooltip(tip("Undo (Ctrl+Z)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.undo(cx)));
        let tb_redo = self
            .icon_button(Icon::Redo, false)
            .id("tl-redo")
            .tooltip(tip("Redo (Ctrl+Shift+Z)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.redo(cx)));
        let tb_import = self
            .icon_button(Icon::Import, false)
            .id("tl-import")
            .tooltip(tip("Import media"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.dialog_import();
                cx.notify();
            }));
        let tb_open = self
            .icon_button(Icon::Folder, false)
            .id("tl-open")
            .tooltip(tip("Open project"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.dialog_open_project();
                cx.notify();
            }));
        let tb_save = self
            .icon_button(Icon::Save, false)
            .id("tl-save")
            .tooltip(tip("Save project"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.dialog_save_project();
                cx.notify();
            }));
        let tb_split = self
            .icon_button(Icon::Split, false)
            .id("tl-split")
            .tooltip(tip("Split at playhead (S)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.split(cx)));
        let tb_delete = self
            .icon_button(Icon::Trash, false)
            .id("tl-delete")
            .tooltip(tip("Delete selected (Del / Backspace)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.delete_selected(cx);
            }));
        let tb_fit = self
            .icon_button(Icon::Fit, false)
            .id("tl-fit")
            .tooltip(tip("Cycle fit mode (F)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.cycle_fit(cx)));
        let tb_project = self
            .icon_button(Icon::Settings, self.show_settings)
            .id("tl-project")
            .tooltip(tip("Project settings"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.open_settings(cx);
            }));
        let tb_snap = self
            .icon_button(Icon::Magnet, self.snap_enabled)
            .id("tl-snap")
            .tooltip(tip("Toggle snapping"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.toggle_snap(cx)));
        let tb_keys = self
            .icon_button(Icon::Keyframe, self.key_tool)
            .id("tl-keys")
            .tooltip(tip("Keyframe tool: select, move, copy and paste keys (K)"))
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.key_tool = !this.key_tool;
                if !this.key_tool {
                    this.selected_keys.clear();
                }
                this.status = if this.key_tool {
                    "Keyframe tool: drag keys, Ctrl+C / Ctrl+V to copy and paste".to_string()
                } else {
                    "Clip tool".to_string()
                };
                cx.notify();
            }));
        let separator = || div().w(px(1.)).h(px(18.)).mx_1().bg(line_soft());

        let zoom_controls = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id("zoom-out")
                    .w(px(24.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .tooltip(tip("Zoom out timeline"))
                    .text_color(rgb(MUTED))
                    .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                    .child(Icon::ZoomOut.el(14.))
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.zoom(0.8, cx);
                    })),
            )
            .child(
                div()
                    .id("zoom-in")
                    .w(px(24.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .tooltip(tip("Zoom in timeline"))
                    .text_color(rgb(MUTED))
                    .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                    .child(Icon::ZoomIn.el(14.))
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.zoom(1.25, cx);
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(format!("{:.0} px/s", pps)),
            );

        let add_track_buttons = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id("add-video-track")
                    .px_2()
                    .rounded_md()
                    .bg(ghost())
                    .cursor_pointer()
                    .tooltip(tip("Add a video track"))
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(24.))
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(Icon::Movie.el(13.).text_color(rgb(ACCENT)))
                    .child("Video")
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.push_undo();
                        let name = this.project.default_track_name(TrackKind::Video);
                        this.project.add_track(TrackKind::Video, &name);
                        this.mark_dirty(cx, true);
                    })),
            )
            .child(
                div()
                    .id("add-audio-track")
                    .px_2()
                    .rounded_md()
                    .bg(ghost())
                    .cursor_pointer()
                    .tooltip(tip("Add an audio track"))
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(24.))
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(Icon::Music.el(13.).text_color(rgb(GREEN)))
                    .child("Audio")
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.push_undo();
                        let name = this.project.default_track_name(TrackKind::Audio);
                        this.project.add_track(TrackKind::Audio, &name);
                        this.mark_dirty(cx, true);
                    })),
            );

        div()
            .flex()
            .flex_col()
            .h(px(self.timeline_height))
            .w_full()
            .mx_1()
            .my_1()
            .rounded_xl()
            .overflow_hidden()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(line_soft())
            .child(tab)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .h(px(TOOLBAR_H))
                    .bg(glass(0xE8))
                    .border_b_1()
                    .border_color(line_soft())
                    .child(tb_undo)
                    .child(tb_redo)
                    .child(separator())
                    .child(tb_import)
                    .child(tb_open)
                    .child(tb_save)
                    .child(separator())
                    .child(tb_split)
                    .child(tb_delete)
                    .child(tb_fit)
                    .child(tb_project)
                    .child(tb_snap)
                    .child(tb_keys)
                    .when(!self.selected_keys.is_empty(), |el| {
                        el.child(
                            div()
                                .px_2()
                                .h(px(24.))
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(accent_soft())
                                .text_xs()
                                .text_color(rgb(ACCENT))
                                .child(format!("{} keys", self.selected_keys.len())),
                        )
                    })
                    .child(separator())
                    .child(zoom_controls)
                    .child(add_track_buttons)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("FPS"))
                            .child(
                                div()
                                    .id("fps-down")
                                    .px_2()
                                    .rounded_md()
                                    .bg(ghost())
                                    .cursor_pointer()
                                    .tooltip(tip("Lower frame rate"))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Minus.el(13.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.step_project_fps(false, cx);
                                    })),
                            )
                            .child({
                                let editing = self.fps_edit.is_some();
                                let label = if let Some(text) = &self.fps_edit {
                                    format!("{text}▏")
                                } else {
                                    fps_text(self.project.fps)
                                };
                                div()
                                    .id("fps-value")
                                    .px_2()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .tooltip(tip("Click to edit frame rate"))
                                    .bg(if editing { accent_soft() } else { ghost() })
                                    .border_1()
                                    .border_color(if editing { accent_line() } else { ghost() })
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(label)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                            if this.fps_edit.is_none() {
                                                this.begin_fps_edit(cx);
                                            } else {
                                                this.commit_fps_edit(cx);
                                            }
                                            cx.stop_propagation();
                                        }),
                                    )
                            })
                            .child(
                                div()
                                    .id("fps-up")
                                    .px_2()
                                    .rounded_md()
                                    .bg(ghost())
                                    .cursor_pointer()
                                    .tooltip(tip("Raise frame rate"))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Plus.el(13.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.step_project_fps(true, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("resolution-pill")
                            .px_2()
                            .rounded_md()
                            .bg(ghost())
                            .border_1()
                            .border_color(line())
                            .cursor_pointer()
                            .tooltip(tip("Project output resolution — open settings"))
                            .hover(|style| style.bg(ghost_hover()))
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .child({
                                let (width, height) = self.project.output_size();
                                format!("{width}×{height}")
                            })
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.open_settings(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                                "{} clips · {} media",
                                self.project
                                    .tracks
                                    .iter()
                                    .map(|t| t.clips.len())
                                    .sum::<usize>(),
                                self.assets.len()
                            ))),
            )
            .child(tracks_column.child(playhead).child(playhead_label))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.timeline_pan = Some((f32_of(event.position.x), f32_of(event.position.y)));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| {
                    if this.timeline_pan.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let (dx, dy) = match event.delta {
                    ScrollDelta::Pixels(p) => (f32_of(p.x), f32_of(p.y)),
                    ScrollDelta::Lines(p) => (p.x * 30.0, p.y * 30.0),
                };
                if event.modifiers.control || event.modifiers.platform {
                    let delta = dx + dy;
                    this.zoom(if delta > 0.0 { 1.12 } else { 0.89 }, cx);
                } else if event.modifiers.shift {
                    let delta = dx + dy;
                    this.scroll =
                        (this.scroll + delta / this.pps.max(1.0)).clamp(0.0, this.max_hscroll());
                    cx.notify();
                } else {
                    let content = this.project.tracks.len() as f32 * ROW_H + 48.0;
                    let view = this.lanes_view_height();
                    let max = (content - view).max(0.0);
                    this.vscroll = (this.vscroll - dy).clamp(0.0, max);
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// Visible thumb for the properties panel, driven by its `ScrollHandle`.
    fn inspector_scrollbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let view_h = f32_of(self.inspector_scroll.bounds().size.height);
        let max_offset = f32_of(self.inspector_scroll.max_offset().y);
        if max_offset <= 0.5 || view_h < 20.0 {
            return div().into_any_element();
        }
        let content_h = view_h + max_offset;
        let thumb_h = (view_h / content_h * view_h).clamp(24.0, view_h);
        let offset = f32_of(self.inspector_scroll.offset().y);
        let travel = (view_h - thumb_h).max(1.0);
        let thumb_top = (offset / max_offset).clamp(0.0, 1.0) * travel;
        div()
            .absolute()
            .right(px(2.))
            .top(px(INSPECTOR_TABS_H + 2.0 + thumb_top))
            .w(px(5.))
            .h(px(thumb_h))
            .rounded_full()
            .bg(with_alpha(MUTED, 0xaa))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(ACCENT)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.inspector_drag = Some((
                        f32_of(event.position.y),
                        f32_of(this.inspector_scroll.offset().y),
                    ));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    fn blend_dropdown(
        &mut self,
        cx: &mut Context<Self>,
        current: BlendMode,
        slot: usize,
    ) -> AnyElement {
        let open = self.inspector_dropdown == Some(InspectorDropdown::Blend);
        let anchor = self.blend_anchor.clone();
        let trigger = div()
            .id(("blend-trigger", slot))
            .w_full()
            .h(px(26.))
            .px_2()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded_md()
            .bg(if open { accent_soft() } else { ghost() })
            .border_1()
            .border_color(if open { accent_line() } else { line_soft() })
            .cursor_pointer()
            .text_xs()
            .text_color(if open { rgb(ACCENT) } else { rgb(TEXT) })
            .hover(|style| style.bg(ghost_hover()))
            .child(Icon::Palette.el(12.).text_color(rgb(ACCENT)))
            .child(SharedString::from(current.label()))
            .child(div().flex_1())
            .child(Icon::ChevronDown.el(11.).text_color(rgb(MUTED)))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, _, _| {
                        *anchor.borrow_mut() = Some(bounds);
                    },
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.inspector_dropdown =
                    if this.inspector_dropdown == Some(InspectorDropdown::Blend) {
                        None
                    } else {
                        Some(InspectorDropdown::Blend)
                    };
                cx.notify();
            }));
        trigger.into_any_element()
    }

    fn ease_dropdown(
        &mut self,
        cx: &mut Context<Self>,
        current: EaseType,
        slot: usize,
    ) -> AnyElement {
        let open = self.inspector_dropdown == Some(InspectorDropdown::Ease);
        let anchor = self.ease_anchor.clone();
        let trigger = div()
            .id(("ease-trigger", slot))
            .w_full()
            .h(px(26.))
            .px_2()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded_md()
            .bg(if open { accent_soft() } else { ghost() })
            .border_1()
            .border_color(if open { accent_line() } else { line_soft() })
            .cursor_pointer()
            .text_xs()
            .text_color(if open { rgb(ACCENT) } else { rgb(TEXT) })
            .hover(|style| style.bg(ghost_hover()))
            .child(Icon::Keyframe.el(11.).text_color(rgb(VIOLET)))
            .child(SharedString::from(current.label()))
            .child(div().flex_1())
            .child(Icon::ChevronDown.el(11.).text_color(rgb(MUTED)))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, _, _| {
                        *anchor.borrow_mut() = Some(bounds);
                    },
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.inspector_dropdown =
                    if this.inspector_dropdown == Some(InspectorDropdown::Ease) {
                        None
                    } else {
                        Some(InspectorDropdown::Ease)
                    };
                cx.notify();
            }));
        trigger.into_any_element()
    }

    fn motion_ease_dropdown(
        &mut self,
        cx: &mut Context<Self>,
        current: EaseType,
        slot: usize,
    ) -> AnyElement {
        let open = self.inspector_dropdown == Some(InspectorDropdown::MotionEase);
        let anchor = self.motion_ease_anchor.clone();
        div()
            .id(("motion-ease-trigger", slot))
            .w_full()
            .h(px(26.))
            .px_2()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded_md()
            .bg(if open { accent_soft() } else { ghost() })
            .border_1()
            .border_color(if open { accent_line() } else { line_soft() })
            .cursor_pointer()
            .text_xs()
            .text_color(if open { rgb(ACCENT) } else { rgb(TEXT) })
            .hover(|style| style.bg(ghost_hover()))
            .child(Icon::Bolt.el(11.).text_color(rgb(GREEN)))
            .child(SharedString::from(current.label()))
            .child(div().flex_1())
            .child(Icon::ChevronDown.el(11.).text_color(rgb(MUTED)))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, _, _| {
                        *anchor.borrow_mut() = Some(bounds);
                    },
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.inspector_dropdown =
                    if this.inspector_dropdown == Some(InspectorDropdown::MotionEase) {
                        None
                    } else {
                        Some(InspectorDropdown::MotionEase)
                    };
                cx.notify();
            }))
            .into_any_element()
    }

    fn blur_dropdown(
        &mut self,
        cx: &mut Context<Self>,
        kind: InspectorDropdown,
        label: String,
        width: f32,
        anchor: Rc<RefCell<Option<Bounds<Pixels>>>>,
        slot: usize,
    ) -> AnyElement {
        let open = self.inspector_dropdown == Some(kind);
        let id = match kind {
            InspectorDropdown::BlurType => "blur-type-trigger",
            _ => "blur-kernel-trigger",
        };
        div()
            .id((id, slot))
            .w(px(width))
            .h(px(24.))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded_full()
            .bg(if open {
                accent_soft()
            } else {
                with_alpha(BG_STAGE, 0xcc)
            })
            .border_1()
            .border_color(if open { accent_line() } else { line_soft() })
            .cursor_pointer()
            .text_xs()
            .text_color(if open { rgb(ACCENT) } else { rgb(TEXT) })
            .hover(|style| style.bg(ghost_hover()))
            .child(SharedString::from(label))
            .child(div().flex_1())
            .child(Icon::ChevronDown.el(10.).text_color(rgb(MUTED)))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, _, _| {
                        *anchor.borrow_mut() = Some(bounds);
                    },
                )
                .absolute()
                .left_0()
                .top_0()
                .size_full(),
            )
            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.inspector_dropdown = if this.inspector_dropdown == Some(kind) {
                    None
                } else {
                    Some(kind)
                };
                cx.stop_propagation();
                cx.notify();
            }))
            .into_any_element()
    }

    /// Overlay menu for the inspector dropdowns. Rendered at the root so it
    /// floats above the timeline and preview instead of reflowing the panel.
    fn inspector_dropdown_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(kind) = self.inspector_dropdown else {
            return div().into_any_element();
        };
        let panel_blur = self.inspector_tab == InspectorTab::Blur;
        let Some(anchor) = *(match kind {
            InspectorDropdown::Blend => self.blend_anchor.borrow(),
            InspectorDropdown::Ease => self.ease_anchor.borrow(),
            InspectorDropdown::MotionEase => self.motion_ease_anchor.borrow(),
            InspectorDropdown::BlurType if panel_blur => self.blur_panel_type_anchor.borrow(),
            InspectorDropdown::BlurKernel if panel_blur => self.blur_panel_kernel_anchor.borrow(),
            InspectorDropdown::BlurType => self.blur_type_anchor.borrow(),
            InspectorDropdown::BlurKernel => self.blur_kernel_anchor.borrow(),
        }) else {
            return div().into_any_element();
        };
        let position = point(
            anchor.origin.x,
            anchor.origin.y + anchor.size.height + px(2.),
        );
        let width = if matches!(
            kind,
            InspectorDropdown::BlurType | InspectorDropdown::BlurKernel
        ) {
            px(156.)
        } else {
            px(INSPECTOR_W - INSPECTOR_RAIL_W - 28.0)
        };
        let mut menu = div()
            .id("inspector-dropdown-menu")
            .w(width)
            .flex()
            .flex_col()
            .gap(px(1.))
            .p_1()
            .rounded_md()
            .bg(rgb(PANEL_2))
            .border_1()
            .border_color(line())
            .shadow_lg();
        match kind {
            InspectorDropdown::Blend => {
                let Some(clip_id) = self.primary_selection() else {
                    self.inspector_dropdown = None;
                    return div().into_any_element();
                };
                let Some((_, clip)) = self.project.clip(clip_id) else {
                    self.inspector_dropdown = None;
                    return div().into_any_element();
                };
                let current = clip.blend;
                for (index, mode) in BlendMode::ALL.iter().copied().enumerate() {
                    let active = mode == current;
                    menu = menu.child(
                        div()
                            .id(("blend-opt", index))
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if active {
                                accent_soft()
                            } else {
                                rgba(0x00000000)
                            })
                            .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(
                                div()
                                    .w(px(12.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(active, |el| {
                                        el.child(Icon::Check.el(11.).text_color(rgb(ACCENT)))
                                    }),
                            )
                            .child(SharedString::from(mode.label()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    this.push_undo();
                                    this.project.set_blend(clip_id, mode);
                                    this.inspector_dropdown = None;
                                    this.mark_dirty(cx, true);
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
            }
            InspectorDropdown::Ease => {
                let Some(clip_id) = self.primary_selection() else {
                    self.inspector_dropdown = None;
                    return div().into_any_element();
                };
                let Some((_, clip)) = self.project.clip(clip_id) else {
                    self.inspector_dropdown = None;
                    return div().into_any_element();
                };
                let clip_start = clip.start;
                let elapsed = (self.playhead - clip_start).max(0.0);
                let current = clip
                    .keys
                    .iter()
                    .find(|key| (key.t - elapsed).abs() < 0.02)
                    .map(|key| key.ease)
                    .unwrap_or(clip.key_ease);
                for (index, ease) in EaseType::ALL.iter().copied().enumerate() {
                    let active = ease == current;
                    menu = menu.child(
                        div()
                            .id(("ease-opt", index))
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if active {
                                accent_soft()
                            } else {
                                rgba(0x00000000)
                            })
                            .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(
                                div()
                                    .w(px(12.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(active, |el| {
                                        el.child(Icon::Check.el(11.).text_color(rgb(ACCENT)))
                                    }),
                            )
                            .child(SharedString::from(ease.label()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    this.push_undo();
                                    this.project.set_key_ease(clip_id, elapsed, ease);
                                    this.inspector_dropdown = None;
                                    this.mark_dirty(cx, true);
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
            }
            InspectorDropdown::MotionEase => {
                let Some(clip_id) = self.primary_selection() else {
                    self.inspector_dropdown = None;
                    return div().into_any_element();
                };
                let current = self
                    .project
                    .clip(clip_id)
                    .and_then(|(_, clip)| clip.motion.as_ref())
                    .map(|motion| motion.ease)
                    .unwrap_or_default();
                for (index, ease) in EaseType::ALL.iter().copied().enumerate() {
                    let active = ease == current;
                    menu = menu.child(
                        div()
                            .id(("motion-ease-opt", index))
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if active {
                                accent_soft()
                            } else {
                                rgba(0x00000000)
                            })
                            .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(
                                div()
                                    .w(px(12.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(active, |el| {
                                        el.child(Icon::Check.el(11.).text_color(rgb(ACCENT)))
                                    }),
                            )
                            .child(SharedString::from(ease.label()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    this.push_undo();
                                    if this.project.set_motion_ease(clip_id, ease) {
                                        this.mark_dirty(cx, true);
                                    }
                                    this.inspector_dropdown = None;
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
            }
            InspectorDropdown::BlurType => {
                let current = self
                    .project
                    .blur_at(self.playhead)
                    .map(|region| region.kind);
                for (index, blur_type) in BlurType::ALL.iter().copied().enumerate() {
                    let active = current == Some(blur_type);
                    menu = menu.child(
                        div()
                            .id(("blur-type-opt", index))
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if active {
                                accent_soft()
                            } else {
                                rgba(0x00000000)
                            })
                            .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(SharedString::from(blur_type.label()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    if let Some(mut region) = this.project.blur_at(this.playhead) {
                                        this.stop_playback();
                                        this.push_undo();
                                        region.kind = blur_type;
                                        this.project.set_blur_at(this.playhead, region);
                                        this.inspector_dropdown = None;
                                        this.mark_dirty(cx, true);
                                    }
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
            }
            InspectorDropdown::BlurKernel => {
                let current = self
                    .project
                    .blur_at(self.playhead)
                    .map(|region| region.kernel);
                for (index, kernel) in BlurRegion::KERNEL_SIZES.iter().copied().enumerate() {
                    let active = current == Some(kernel);
                    menu = menu.child(
                        div()
                            .id(("blur-kernel-opt", index))
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if active {
                                accent_soft()
                            } else {
                                rgba(0x00000000)
                            })
                            .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(format!("{kernel} × {kernel}"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    if let Some(mut region) = this.project.blur_at(this.playhead) {
                                        this.stop_playback();
                                        this.push_undo();
                                        region.kernel = kernel;
                                        this.project.set_blur_at(this.playhead, region);
                                        this.inspector_dropdown = None;
                                        this.mark_dirty(cx, true);
                                    }
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
            }
        }
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .position(position)
            .snap_to_window_with_margin(px(8.))
            .child(menu)
            .into_any_element()
    }

    /// Floating asset picker for "set project resolution from asset".
    /// Track a pointer resting on an asset name.
    ///
    /// The overlay itself is only built once the dwell time has passed; until
    /// then this is a single struct update, so hovering costs nothing per
    /// frame.
    /// Dropdown attached to a clip's key badge. Lists every key on the clip so
    /// they are discoverable without hunting for the tiny timeline diamonds.
    fn key_menu_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(menu) = self.key_menu else {
            return div().into_any_element();
        };
        let Some((_, clip)) = self
            .project
            .clip(menu.clip)
            .map(|(_, c)| (menu.clip, c.clone()))
        else {
            self.key_menu = None;
            return div().into_any_element();
        };
        let title = clip.name.clone();
        let start = clip.start;
        let keys = clip.keys.clone();
        let total = keys.len();
        let mut list = div().flex().flex_col().gap(px(1.));
        if keys.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child("No keyframes on this clip yet"),
            );
        } else {
            for (index, key) in keys.iter().enumerate() {
                let key_time = key.t;
                let selected = self.selected_keys.contains(&(menu.clip, index));
                list = list.child(
                    div()
                        .id(("key-menu-row", index))
                        .h(px(24.))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if selected {
                            accent_soft()
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(|style| style.bg(ghost_hover()))
                        .text_xs()
                        .text_color(if selected { rgb(ACCENT) } else { rgb(TEXT) })
                        .child(Icon::Keyframe.el(10.).text_color(rgb(VIOLET)))
                        .child(SharedString::from(format!("{:.2}s", key_time)))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_color(rgb(FAINT))
                                .child(SharedString::from(format!(
                                    "{:.0}% · {}",
                                    key.scale * 100.0,
                                    key.ease.label()
                                ))),
                        )
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.stop_playback();
                            this.select_only(menu.clip);
                            this.selected_keys.clear();
                            this.selected_keys.push((menu.clip, index));
                            this.playhead =
                                (start + key_time).clamp(0.0, this.project.duration().max(0.0));
                            this.reveal_playhead();
                            this.key_menu = None;
                            this.request_preview(false);
                            cx.notify();
                        })),
                );
            }
        }
        let clip_id = menu.clip;
        let action_row = |label: &'static str, id: (&'static str, usize), accent: bool| {
            div()
                .id(id)
                .h(px(23.))
                .px_2()
                .flex()
                .items_center()
                .rounded_md()
                .cursor_pointer()
                .bg(if accent { accent_soft() } else { ghost() })
                .text_xs()
                .text_color(if accent { rgb(ACCENT) } else { rgb(MUTED) })
                .hover(|style| style.bg(ghost_hover()))
                .child(SharedString::from(label))
        };
        div()
            .id("clip-key-menu")
            .absolute()
            .left(px(menu.x.clamp(8.0, 1200.0)))
            .top(px((menu.y + 6.0).clamp(8.0, 900.0)))
            .w(px(258.))
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded_md()
            .bg(rgb(PANEL_2))
            .border_1()
            .border_color(line())
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .child(Icon::Keyframe.el(12.).text_color(rgb(VIOLET)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .truncate()
                            .child(SharedString::from(title)),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(SharedString::from(format!("{total} keys"))),
                    ),
            )
            .child(
                div()
                    .id("key-menu-list")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .child(list),
            )
            .child(div().h(px(1.)).w_full().bg(line_soft()))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        action_row("Copy", ("key-menu-copy", clip_id as usize), false).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.select_only(clip_id);
                                this.selected_keys.clear();
                                this.key_menu = None;
                                this.copy_selected_keys(cx);
                            }),
                        ),
                    )
                    .child(
                        action_row("Paste", ("key-menu-paste", clip_id as usize), false).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.select_only(clip_id);
                                this.key_menu = None;
                                this.paste_keys(cx);
                            }),
                        ),
                    )
                    .child(
                        action_row("Key here", ("key-menu-add", clip_id as usize), true).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let elapsed = this
                                    .project
                                    .clip(clip_id)
                                    .map(|(_, c)| (this.playhead - c.start).max(0.0))
                                    .unwrap_or(0.0);
                                this.project.add_transform_key(clip_id, elapsed);
                                this.mark_dirty(cx, true);
                            }),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn set_name_hover(
        &mut self,
        hovered: bool,
        clip: ClipId,
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            // Re-entering the same label keeps the existing timer rather than
            // restarting it, so a jittery pointer still gets the overlay.
            if self.name_hover.as_ref().map(|hover| &hover.text) == Some(&text) {
                return;
            }
            let mouse = window.mouse_position();
            self.name_hover = Some(NameHover {
                clip,
                text,
                anchor: point(mouse.x + px(12.), mouse.y + px(20.)),
                started: Instant::now(),
            });
            // A different label: drop the old overlay immediately.
            if self.name_overlay.take().is_some() {
                cx.notify();
            }
            return;
        }
        if self.name_hover.take().is_some() | self.name_overlay.take().is_some() {
            cx.notify();
        }
    }

    /// Full asset name shown below the pointer after a short dwell.
    fn asset_name_overlay(&self) -> AnyElement {
        let Some((text, anchor)) = &self.name_overlay else {
            return div().into_any_element();
        };
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .position(*anchor)
            .snap_to_window_with_margin(px(8.))
            .child(
                div()
                    .max_w(px(520.))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(glass_strong(0xf7))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(text.clone()),
            )
            .into_any_element()
    }

    fn settings_asset_dropdown_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(anchor) = *self.settings_asset_anchor.borrow() else {
            return div().into_any_element();
        };
        let mut paths = self.project.media_paths();
        paths.sort_by(|a, b| {
            let an = a
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let bn = b
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            an.cmp(&bn)
        });
        let position = point(
            anchor.origin.x,
            anchor.origin.y + anchor.size.height + px(2.),
        );
        let mut menu = div()
            .id("settings-asset-menu")
            .w(px(400.))
            .max_h(px(380.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(1.))
            .p_1()
            .rounded_md()
            .bg(rgb(PANEL_2))
            .border_1()
            .border_color(line())
            .shadow_lg();
        if paths.is_empty() {
            menu = menu.child(
                div()
                    .px_2()
                    .py_3()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("No project media yet"),
            );
        }
        for (index, path) in paths.into_iter().enumerate() {
            let media = self.assets.get(&path).map(|asset| asset.media.clone());
            let thumb = self.thumbs.get(&path).cloned();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let ext = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_else(|| "FILE".to_string());
            let (type_label, icon, has_frame, detail) = match &media {
                Some(media) => {
                    let (label, icon) = match media.kind {
                        MediaKind::Video => ("Video", Icon::Movie),
                        MediaKind::Audio => ("Audio", Icon::Music),
                        MediaKind::Image => ("Image", Icon::Photo),
                    };
                    let has_frame = media.width >= 16 && media.height >= 16;
                    let detail = if has_frame {
                        format!("{ext} · {label} · {}×{}", media.width, media.height)
                    } else {
                        format!("{ext} · {label}")
                    };
                    (label, icon, has_frame, detail)
                }
                None => ("Loading", Icon::Spinner, false, ext.clone()),
            };
            let art = div()
                .w(px(48.))
                .h(px(32.))
                .flex_none()
                .overflow_hidden()
                .rounded_sm()
                .bg(with_alpha(ACCENT, 0x14))
                .border_1()
                .border_color(line_soft());
            let art = if let Some(thumb) = thumb {
                art.child(
                    img(ImageSource::Render(thumb))
                        .object_fit(ObjectFit::Cover)
                        .size_full(),
                )
            } else {
                art.flex()
                    .items_center()
                    .justify_center()
                    .child(icon.el(15.).text_color(rgb(MUTED)))
            };
            let path_for_click = path.clone();
            menu = menu.child(
                div()
                    .id(("asset-resolution", index))
                    .w_full()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(ghost_hover()))
                    .child(art)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .truncate()
                                    .child(SharedString::from(name)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child(SharedString::from(detail)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if has_frame { rgb(ACCENT) } else { rgb(FAINT) })
                            .child(if has_frame {
                                "Use size"
                            } else if type_label == "Audio" {
                                "No frame"
                            } else {
                                "Loading"
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            if has_frame {
                                this.apply_asset_resolution(&path_for_click, cx);
                            } else {
                                this.settings_asset_dropdown = false;
                                this.status = "That asset has no usable frame size".to_string();
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }),
                    ),
            );
        }
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .position(position)
            .snap_to_window_with_margin(px(8.))
            .child(menu)
            .into_any_element()
    }

    /// Blur tab: controls the viewport blur gizmo without needing a clip
    /// selection. Type/kernel menus mirror the quick controls over the camera.
    fn blur_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let region = self.project.blur_at(self.playhead);
        let has_key = self.project.has_blur_key(self.playhead);
        let key_count = self.project.blur_keys.len();
        let draw_mode = self.blur_draw_mode;
        let keys = self.project.blur_keys.clone();
        let ease = self.project.blur_key_ease;

        let heading = |text: &'static str| {
            div()
                .text_xs()
                .text_color(rgb(FAINT))
                .child(SharedString::from(text))
        };
        let pill = |text: String| {
            div()
                .h(px(22.))
                .px_2()
                .flex()
                .items_center()
                .rounded_md()
                .bg(rgb(BG_STAGE))
                .border_1()
                .border_color(line_soft())
                .text_xs()
                .text_color(rgb(ACCENT))
                .child(SharedString::from(text))
        };
        let action = |id: (&'static str, usize), label: &'static str, icon: Icon| {
            div()
                .id(id)
                .h(px(24.))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .rounded_md()
                .bg(ghost())
                .border_1()
                .border_color(line_soft())
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(MUTED))
                .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                .child(icon.el(11.))
                .child(SharedString::from(label))
        };

        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(heading("VIEWPORT BLUR"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("blur-tab-draw")
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_md()
                            .bg(if draw_mode { accent_soft() } else { ghost() })
                            .border_1()
                            .border_color(if draw_mode {
                                accent_line()
                            } else {
                                line_soft()
                            })
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if draw_mode { rgb(ACCENT) } else { rgb(TEXT) })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::Adjust.el(12.).text_color(rgb(VIOLET)))
                            .child(if draw_mode {
                                "Cancel draw"
                            } else {
                                "Draw blur"
                            })
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                this.stop_playback();
                                this.blur_draw_mode = !this.blur_draw_mode;
                                this.status = if this.blur_draw_mode {
                                    "Drag on the camera to draw a blur shape".to_string()
                                } else {
                                    "Blur drawing cancelled".to_string()
                                };
                                // The panel is outside the camera bounds; keep the
                                // root click-away handler from cancelling draw mode.
                                cx.stop_propagation();
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .when(region.is_some(), |el| {
                        el.child(
                            action(("blur-tab-clear", 0), "Remove", Icon::Trash).on_click(
                                cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.stop_playback();
                                    this.push_undo();
                                    this.project.clear_blur();
                                    this.blur_draw_mode = false;
                                    this.status = "Viewport blur removed".to_string();
                                    this.mark_dirty(cx, true);
                                }),
                            ),
                        )
                    }),
            );

        let Some(region) = region else {
            body = body
                .child(div().text_xs().text_color(rgb(MUTED)).child(
                    "No blur mask yet. Choose Draw blur, then drag a shape over the camera.",
                ))
                .child(
                    action(("blur-tab-add", 0), "Add centred mask", Icon::Plus).on_click(
                        cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.stop_playback();
                            this.push_undo();
                            this.project
                                .set_blur_at(this.playhead, BlurRegion::default());
                            this.mark_dirty(cx, true);
                        }),
                    ),
                );
            return body.into_any_element();
        };

        let type_anchor = self.blur_panel_type_anchor.clone();
        let kernel_anchor = self.blur_panel_kernel_anchor.clone();
        body = body
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(self.blur_dropdown(
                        cx,
                        InspectorDropdown::BlurType,
                        region.kind.label().to_string(),
                        116.,
                        type_anchor,
                        1,
                    ))
                    .child(self.blur_dropdown(
                        cx,
                        InspectorDropdown::BlurKernel,
                        format!("{} × {}", region.kernel, region.kernel),
                        92.,
                        kernel_anchor,
                        1,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("blur-tab-shape")
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::AspectRatio.el(11.).text_color(rgb(MUTED)))
                            .child(SharedString::from(region.shape.label()))
                            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(mut region) = this.project.blur_at(this.playhead) {
                                    this.stop_playback();
                                    this.push_undo();
                                    region.shape = region.shape.next();
                                    this.project.set_blur_at(this.playhead, region);
                                    this.mark_dirty(cx, true);
                                }
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child("Drag the mask or its corners in the viewport"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(pill(format!("X {:.0}%", region.x * 100.0)))
                    .child(pill(format!("Y {:.0}%", region.y * 100.0)))
                    .child(pill(format!("W {:.0}%", region.w * 100.0)))
                    .child(pill(format!("H {:.0}%", region.h * 100.0))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(heading("BLUR KEYS"))
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(format!("{key_count} keys")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        action(
                            ("blur-tab-key", 0),
                            if has_key { "Remove key" } else { "Add key" },
                            Icon::Keyframe,
                        )
                        .on_click(cx.listener(
                            |this, _: &gpui::ClickEvent, _, cx| {
                                this.stop_playback();
                                this.push_undo();
                                if this.project.has_blur_key(this.playhead) {
                                    this.project.remove_blur_key(this.playhead);
                                } else {
                                    this.project.add_blur_key(this.playhead);
                                }
                                this.mark_dirty(cx, true);
                            },
                        )),
                    )
                    .child(
                        div()
                            .id("blur-tab-ease")
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|style| style.bg(ghost_hover()))
                            .child(format!("Ease: {}", ease.label()))
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.stop_playback();
                                this.push_undo();
                                this.project.set_blur_key_ease(this.playhead, ease.next());
                                this.mark_dirty(cx, true);
                            })),
                    ),
            );

        if keys.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child("Add a key, then edit the mask at another time to animate it."),
            );
        } else {
            let mut chips = div().flex().flex_wrap().gap_1();
            for (index, key) in keys.iter().enumerate() {
                let key_time = key.t;
                let active = (self.playhead - key_time).abs() < 0.02;
                chips = chips.child(
                    div()
                        .id(("blur-key-chip", index))
                        .px_2()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .flex_none()
                        .bg(if active { accent_soft() } else { ghost() })
                        .border_1()
                        .border_color(if active { accent_line() } else { line_soft() })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                        .hover(|style| style.bg(ghost_hover()))
                        .child(Icon::Keyframe.el(10.).text_color(rgb(VIOLET)))
                        .child(format!(
                            "{}{}",
                            short_duration(key_time),
                            if key.ease.is_linear() {
                                String::new()
                            } else {
                                format!(" · {}", key.ease.label())
                            }
                        ))
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.stop_playback();
                            this.playhead = key_time;
                            this.request_preview(false);
                            cx.notify();
                        })),
                );
            }
            body = body.child(chips);
        }

        body.into_any_element()
    }

    /// Vertical tool rail that turns the inspector into the editing hub for
    /// both panel navigation and viewport drawing modes.
    fn inspector_tool_rail(&self, cx: &mut Context<Self>, keys_len: usize, blur_len: usize) -> Div {
        let active = self.active_inspector_tool();
        let mut rail = div()
            .w(px(INSPECTOR_RAIL_W))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .py_2()
            .bg(with_alpha(PANEL, 0xda))
            .border_r_1()
            .border_color(line_soft());
        for tool in InspectorTool::ALL {
            let selected = tool == active;
            let mut button = div()
                .id(("inspector-tool", tool as usize))
                .relative()
                .w(px(30.))
                .h(px(30.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(if selected {
                    accent_soft()
                } else {
                    rgba(0x00000000)
                })
                .border_1()
                .border_color(if selected {
                    accent_line()
                } else {
                    rgba(0x00000000)
                })
                .cursor_pointer()
                .tooltip(tooltip_for(tool.tip()))
                .hover(move |style| {
                    style.bg(if selected {
                        accent_soft()
                    } else {
                        ghost_hover()
                    })
                })
                .child(tool.icon().el(14.).text_color(if selected {
                    rgb(ACCENT)
                } else {
                    rgb(MUTED)
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.set_inspector_tool(tool, cx);
                        cx.stop_propagation();
                    }),
                );
            let has_badge = matches!(tool, InspectorTool::Keys) && keys_len > 0
                || matches!(tool, InspectorTool::Blur) && blur_len > 0;
            if has_badge {
                button = button.child(
                    div()
                        .absolute()
                        .right(px(4.))
                        .top(px(4.))
                        .w(px(5.))
                        .h(px(5.))
                        .rounded_full()
                        .bg(rgb(ACCENT)),
                );
            }
            rail = rail.child(button);
            if tool == InspectorTool::Select {
                rail = rail.child(div().w(px(22.)).h(px(1.)).my_1().bg(line_soft()));
            }
        }
        rail
    }

    /// Slim header above the inspector content: the active tool name and the
    /// counts that matter for that tool replace the old horizontal tab strip.
    fn inspector_panel_header(&self, tool: InspectorTool, keys_len: usize, blur_len: usize) -> Div {
        let meta = match tool {
            InspectorTool::Keys => {
                format!("{keys_len} key{}", if keys_len == 1 { "" } else { "s" })
            }
            InspectorTool::Blur => {
                format!("{blur_len} key{}", if blur_len == 1 { "" } else { "s" })
            }
            _ => String::new(),
        };
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .h(px(INSPECTOR_TABS_H))
            .w_full()
            .flex_none()
            .px_3()
            .border_b_1()
            .border_color(line_soft())
            .child(tool.icon().el(12.).text_color(rgb(ACCENT)))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(tool.label())),
            )
            .child(div().flex_1())
            .when(!meta.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(FAINT))
                        .child(SharedString::from(meta)),
                )
            })
    }

    /// Shared inspector layout: tool rail on the left, active-tool header and
    /// scrollable content on the right.
    fn inspector_body(
        &self,
        rail: Div,
        header: Div,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .size_full()
            .child(rail)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .child(header)
                    .child(
                        div()
                            .id("inspector-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .px_3()
                            .py_3()
                            .track_scroll(&self.inspector_scroll)
                            .overflow_y_scroll()
                            .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                            .child(content),
                    ),
            )
            .into_any_element()
    }

    /// Properties panel: a vertical sidebar that sits to the left of the
    /// composition stage, mirroring the audio meter on the right.
    fn clip_inspector(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let shell = |body: AnyElement, scrollbar: AnyElement| {
            div()
                .w(px(INSPECTOR_W))
                .h_full()
                .flex_none()
                .relative()
                .flex()
                .flex_col()
                .bg(glass(0xE8))
                .border_r_1()
                .border_color(line_soft())
                .overflow_hidden()
                .child(body)
                .child(scrollbar)
        };

        let selected = self.primary_selection().and_then(|clip_id| {
            self.project
                .clip(clip_id)
                .map(|(_, clip)| (clip_id, clip.clone()))
        });
        let keys_len = selected
            .as_ref()
            .map(|(_, clip)| clip.keys.len())
            .unwrap_or(0);
        let blur_len = self.project.blur_keys.len();
        let active_tool = self.active_inspector_tool();
        let rail = self.inspector_tool_rail(cx, keys_len, blur_len);
        let panel_header = self.inspector_panel_header(active_tool, keys_len, blur_len);

        let Some((clip_id, clip)) = selected else {
            let content: AnyElement = if self.inspector_tab == InspectorTab::Blur {
                self.blur_panel(cx)
            } else if self.inspector_tab == InspectorTab::Keyframes {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .py_10()
                    .items_center()
                    .child(Icon::Keyframe.el(22.).text_color(rgb(VIOLET)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Select a clip to edit its keyframes"),
                    )
                    .into_any_element()
            } else if self.inspector_tab == InspectorTab::Chroma {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .py_10()
                    .items_center()
                    .child(Icon::Palette.el(22.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Select a clip to edit its chroma key"),
                    )
                    .into_any_element()
            } else if self.inspector_tab == InspectorTab::Motion {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .py_10()
                    .items_center()
                    .child(Icon::Bolt.el(22.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Select a clip to track or pin"),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_4()
                    .py_10()
                    .child(Icon::Adjust.el(22.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("No layer selected"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .text_center()
                            .child("Select a clip in the timeline to edit its properties"),
                    )
                    .into_any_element()
            };
            let body = self.inspector_body(rail, panel_header, content, cx);
            let scrollbar = self.inspector_scrollbar(cx);
            return shell(body, scrollbar).into_any_element();
        };

        let name = clip.name.clone();
        let has_audio = clip.has_audio;
        let is_visual = clip.kind != MediaKind::Audio;
        let fit = clip.fit;
        let repeat = clip.repeat;
        let blend = clip.blend;
        let brightness = clip.brightness;
        let contrast = clip.contrast;
        let saturation = clip.saturation;
        let chroma_key = clip.chroma_key;
        let key_color = clip.key_color;
        let key_tolerance = clip.key_tolerance;
        let key_softness = clip.key_softness;
        let keys_len = clip.keys.len();
        let keys = clip.keys.clone();
        let default_ease = clip.key_ease;
        let clip_start = clip.start;
        let elapsed = (self.playhead - clip_start).max(0.0);
        let key_ease = clip
            .keys
            .iter()
            .find(|key| (key.t - elapsed).abs() < 0.02)
            .map(|key| key.ease)
            .unwrap_or(default_ease);
        let sample = clip.transform_at(elapsed);
        let has_key = self.project.has_transform_key(clip_id, elapsed);
        let has_gain_key = self.project.has_gain_key(clip_id, elapsed);
        let gain = clip.gain_at(elapsed);
        let gain_pct = (gain * 100.0).round() as i32;
        let speed = clip.speed();
        let opacity = sample.opacity;
        let opacity_pct = (opacity * 100.0).round() as i32;
        let id = clip_id as usize;
        let kind_icon = match clip.kind {
            MediaKind::Video => Icon::Movie,
            MediaKind::Audio => Icon::Music,
            MediaKind::Image => Icon::Photo,
        };
        let kind_tint = match clip.kind {
            MediaKind::Video => ACCENT,
            MediaKind::Audio => GREEN,
            MediaKind::Image => AMBER,
        };
        let clip_thumb = if clip.kind == MediaKind::Audio {
            None
        } else {
            self.thumbs.get(&clip.path).cloned()
        };
        // The source rate is only meaningful for video, and it can differ from
        // the project rate, so show what the file itself runs at.
        let source_rate = (clip.kind == MediaKind::Video && clip.source_fps > 1.0)
            .then(|| format!(" · {} fps source", fps_text(clip.source_fps)))
            .unwrap_or_default();
        // Probed file facts: what the asset actually is, as opposed to how the
        // clip is laid out on the timeline. Audio has no resolution and stills
        // have no bitrate, so each part only appears when it says something.
        let file_name = clip
            .path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let missing = self.missing_assets.contains(&clip.path);
        let asset_media = self.assets.get(&clip.path).map(|asset| asset.media.clone());
        // Container, frame size and bitrate: what the file is, as opposed to how
        // the clip is laid out. Falls back to the values stored on the clip when
        // the media is not (or no longer) in the cache.
        let (detail_w, detail_h) = match &asset_media {
            Some(media) => (media.width, media.height),
            None => (clip.source_width, clip.source_height),
        };
        let asset_details = asset_detail_label(
            &clip.path,
            (detail_w, detail_h),
            asset_media.as_ref().map(|media| media.bitrate).unwrap_or(0),
        );

        let heading = |text: &'static str| {
            div()
                .text_xs()
                .text_color(rgb(FAINT))
                .child(SharedString::from(text))
        };
        let row = |label: &'static str| {
            div().flex().items_center().gap_1().child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(SharedString::from(label)),
            )
        };
        let step_button = |slot: (&'static str, usize), icon: Icon| {
            div()
                .id(slot)
                .w(px(22.))
                .h(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(ghost())
                .cursor_pointer()
                .text_color(rgb(MUTED))
                .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                .child(icon.el(12.))
        };
        let value_pill = |text: String| {
            div()
                .h(px(22.))
                .min_w(px(46.))
                .px_1p5()
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgb(BG_STAGE))
                .border_1()
                .border_color(line_soft())
                .text_xs()
                .text_color(rgb(ACCENT))
                .child(SharedString::from(text))
        };
        let toggle_pill =
            |label: String, active: bool, slot: (&'static str, usize), icon: Option<Icon>| {
                div()
                    .id(slot)
                    .h(px(24.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .bg(if active { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(if active { accent_line() } else { line_soft() })
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if active { rgb(ACCENT) } else { rgb(MUTED) })
                    .hover(|style| style.bg(ghost_hover()))
                    .when_some(icon, |el, icon| {
                        el.child(icon.el(11.).text_color(if active {
                            rgb(ACCENT)
                        } else {
                            rgb(MUTED)
                        }))
                    })
                    .child(SharedString::from(label))
            };

        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child({
                let art = div()
                    .w(px(36.))
                    .h(px(30.))
                    .flex_none()
                    .overflow_hidden()
                    .rounded_md()
                    .bg(with_alpha(kind_tint, 0x18))
                    .border_1()
                    .border_color(line_soft());
                if let Some(thumb) = clip_thumb {
                    art.child(
                        img(ImageSource::Render(thumb))
                            .object_fit(ObjectFit::Cover)
                            .size_full(),
                    )
                } else {
                    art.flex()
                        .items_center()
                        .justify_center()
                        .child(kind_icon.el(15.).text_color(rgb(kind_tint)))
                }
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        // The row truncates, so hovering it surfaces the whole
                        // file name in an overlay after a short dwell.
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .truncate()
                            .child(SharedString::from(name.clone()))
                            .id(("asset-name", id))
                            .on_hover(cx.listener({
                                let full_name = SharedString::from(file_name.clone());
                                move |this, hovered: &bool, window, cx| {
                                    this.set_name_hover(
                                        *hovered,
                                        clip_id,
                                        full_name.clone(),
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(div().text_xs().text_color(rgb(FAINT)).child(format!(
                        "{} · {}{source_rate}",
                        match clip.kind {
                            MediaKind::Video => "video",
                            MediaKind::Audio => "audio",
                            MediaKind::Image => "image",
                        },
                        short_duration(clip.duration)
                    )))
                    .when(!asset_details.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(rgb(FAINT))
                                .truncate()
                                .child(SharedString::from(asset_details)),
                        )
                    }),
            );

        let source_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("SOURCE"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_xs()
                            .text_color(if missing { rgb(DANGER) } else { rgb(MUTED) })
                            .truncate()
                            .child(SharedString::from(file_name.clone())),
                    )
                    .child(
                        toggle_pill(
                            "Replace…".to_string(),
                            false,
                            ("replace-media", id),
                            Some(Icon::Replace),
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.dialog_replace_media(clip_id);
                                cx.stop_propagation();
                                cx.notify();
                            },
                        )),
                    ),
            )
            .when(missing, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(Icon::Warning.el(11.).text_color(rgb(DANGER)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(DANGER))
                                .child("Source file is missing — replace it to restore this clip"),
                        ),
                )
            });

        let transform_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("TRANSFORM"))
            .child(
                row("Fit").child(
                    div()
                        .id(("fit-cycle", id))
                        .h(px(22.))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .bg(ghost())
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .hover(|style| style.bg(ghost_hover()))
                        .child(Icon::AspectRatio.el(12.).text_color(rgb(MUTED)))
                        .child(SharedString::from(fit.label()))
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.cycle_fit(cx);
                        })),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Scale"))
                            .child(value_pill(format!("{:.0}%", sample.scale * 100.0))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Rotate"))
                            .child(value_pill(format!("{:.0}°", sample.rotation))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Skew"))
                            .child(value_pill(format!("{:.0}°", sample.skew))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Morph"))
                            .child(value_pill(format!(
                                "{:.2}×/{:.2}×",
                                sample.morph_x, sample.morph_y
                            ))),
                    ),
            )
            .child(
                row("Speed")
                    .child(
                        step_button(("speed-down", id), Icon::Minus).on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let speed = (this
                                    .project
                                    .clip(clip_id)
                                    .map(|(_, clip)| clip.speed())
                                    .unwrap_or(1.0)
                                    - 0.25)
                                    .max(0.25);
                                let changed = this.project.set_speed(clip_id, speed, 0.05);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                                if changed {
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                }
                            },
                        )),
                    )
                    .child(value_pill(format!("{:.2}×", speed)))
                    .child(
                        step_button(("speed-up", id), Icon::Plus).on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let speed = (this
                                    .project
                                    .clip(clip_id)
                                    .map(|(_, clip)| clip.speed())
                                    .unwrap_or(1.0)
                                    + 0.25)
                                    .min(8.0);
                                let changed = this.project.set_speed(clip_id, speed, 0.05);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                                if changed {
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        toggle_pill(
                            "1×".to_string(),
                            (speed - 1.0).abs() < 0.01,
                            ("speed-reset", id),
                            Some(Icon::Rotate),
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let changed = this.project.set_speed(clip_id, 1.0, 0.05);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                                if changed {
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                }
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        toggle_pill(
                            "Reset".to_string(),
                            false,
                            ("reset-xform", id),
                            Some(Icon::Rotate),
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.reset_transform(clip_id);
                                this.mark_dirty(cx, true);
                                this.retrack_motion_if_calculated(clip_id, cx);
                            },
                        )),
                    )
                    .child(
                        toggle_pill(
                            "Loop".to_string(),
                            repeat,
                            ("loop-toggle", id),
                            Some(Icon::Loop),
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.toggle_repeat(clip_id);
                                this.mark_dirty(cx, true);
                            },
                        )),
                    ),
            );

        let mut opacity_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("COMPOSITE"))
            .child(self.blend_dropdown(cx, blend, id));

        if is_visual {
            opacity_section = opacity_section.child(
                row("Opacity")
                    .child(
                        step_button(("op-down", id), Icon::Minus).on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.set_opacity_at(clip_id, elapsed, opacity - 0.1);
                                this.mark_dirty(cx, true);
                            },
                        )),
                    )
                    .child(value_pill(format!("{opacity_pct}%")))
                    .child(step_button(("op-up", id), Icon::Plus).on_click(cx.listener(
                        move |this, _: &gpui::ClickEvent, _, cx| {
                            this.push_undo();
                            this.project.set_opacity_at(clip_id, elapsed, opacity + 0.1);
                            this.mark_dirty(cx, true);
                        },
                    ))),
            );
        }

        let mut audio_section = div().flex().flex_col().gap_1();
        if has_audio {
            audio_section = audio_section.child(heading("AUDIO")).child(
                row("Volume")
                    .child(
                        step_button(("vol-down", id), Icon::Minus).on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.set_gain_at(clip_id, elapsed, gain - 0.1);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                            },
                        )),
                    )
                    .child(value_pill(format!("{gain_pct}%")))
                    .child(
                        step_button(("vol-up", id), Icon::Plus).on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.set_gain_at(clip_id, elapsed, gain + 0.1);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                            },
                        )),
                    )
                    .child(
                        div()
                            .id(("vol-mute", id))
                            .w(px(22.))
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if gain <= 0.001 {
                                with_alpha(DANGER, 0x22)
                            } else {
                                ghost()
                            })
                            .text_color(if gain <= 0.001 {
                                rgb(DANGER)
                            } else {
                                rgb(MUTED)
                            })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::Mute.el(12.))
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                let next = if gain > 0.001 { 0.0 } else { 1.0 };
                                this.push_undo();
                                this.project.set_gain_at(clip_id, elapsed, next);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                            })),
                    )
                    .child(
                        div()
                            .id(("vol-key", id))
                            .h(px(22.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_md()
                            .bg(if has_gain_key { accent_soft() } else { ghost() })
                            .border_1()
                            .border_color(if has_gain_key {
                                accent_line()
                            } else {
                                line_soft()
                            })
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if has_gain_key {
                                rgb(ACCENT)
                            } else {
                                rgb(MUTED)
                            })
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::Keyframe.el(11.).text_color(rgb(VIOLET)))
                            .child(if has_gain_key { "Key on" } else { "Key" })
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let elapsed = (this.playhead - clip_start).max(0.0);
                                this.project.toggle_gain_key(clip_id, elapsed);
                                this.mark_dirty(cx, true);
                                this.request_audio_mix();
                            })),
                    ),
            );
        }

        let mut fx_section = div().flex().flex_col().gap_1();
        if is_visual {
            fx_section = fx_section.child(heading("EFFECTS"));
            let effects = [
                ("Brightness", brightness, 0.05f32, "fx-b"),
                ("Contrast", contrast - 1.0, 0.05, "fx-c"),
                ("Saturation", saturation - 1.0, 0.05, "fx-s"),
            ];
            for (pi, (label_text, value, step, key)) in effects.into_iter().enumerate() {
                let current = value;
                fx_section = fx_section.child(
                    row(label_text)
                        .child(
                            step_button(("fx-minus", id * 8 + pi), Icon::Minus).on_click(
                                cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    let next = current - step;
                                    let (b, c, s) = (brightness, contrast, saturation);
                                    match key {
                                        "fx-b" => this.project.set_effects(clip_id, next, c, s),
                                        "fx-c" => {
                                            this.project.set_effects(clip_id, b, 1.0 + next, s)
                                        }
                                        _ => this.project.set_effects(clip_id, b, c, 1.0 + next),
                                    }
                                    this.mark_dirty(cx, true);
                                }),
                            ),
                        )
                        .child(value_pill(format!("{:+.0}%", current * 100.0)))
                        .child(step_button(("fx-plus", id * 8 + pi), Icon::Plus).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let next = current + step;
                                let (b, c, s) = (brightness, contrast, saturation);
                                match key {
                                    "fx-b" => this.project.set_effects(clip_id, next, c, s),
                                    "fx-c" => this.project.set_effects(clip_id, b, 1.0 + next, s),
                                    _ => this.project.set_effects(clip_id, b, c, 1.0 + next),
                                }
                                this.mark_dirty(cx, true);
                            }),
                        )),
                );
            }
        }

        let animation_header = div()
            .flex()
            .items_center()
            .child(heading("ANIMATION"))
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child(format!("{keys_len} keys")),
            );
        let animation_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(animation_header)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        toggle_pill(
                            "Key".to_string(),
                            has_key,
                            ("key-toggle", id),
                            Some(Icon::Keyframe),
                        )
                        .on_click(cx.listener(
                            move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let elapsed = (this.playhead - clip_start).max(0.0);
                                if this.project.has_transform_key(clip_id, elapsed) {
                                    this.project.remove_transform_key(clip_id, elapsed);
                                } else {
                                    this.project.add_transform_key(clip_id, elapsed);
                                }
                                this.mark_dirty(cx, true);
                            },
                        )),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(("key-clear", id))
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                            .child("Clear")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.clear_transform_keys(clip_id);
                                this.mark_dirty(cx, true);
                            })),
                    ),
            )
            .child(self.ease_dropdown(cx, key_ease, id));

        let mut chroma_section = div().flex().flex_col().gap_1();
        if !is_visual {
            chroma_section = chroma_section.child(heading("CHROMA KEY")).child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("Audio clips do not have a chroma key"),
            );
        }
        if is_visual {
            let preset_colors: [(&'static str, [u8; 3]); 4] = [
                ("Green", [0, 177, 64]),
                ("Blue", [0, 71, 187]),
                ("Magenta", [187, 0, 187]),
                ("Black", [0, 0, 0]),
            ];
            let mut swatches = div().flex().items_center().gap_1();
            for (index, (label, color)) in preset_colors.into_iter().enumerate() {
                let selected = key_color == color;
                swatches = swatches.child(
                    div()
                        .id(("key-color", index))
                        .w(px(20.))
                        .h(px(20.))
                        .rounded_sm()
                        .bg(rgb((color[0] as u32) << 16
                            | (color[1] as u32) << 8
                            | color[2] as u32))
                        .border_1()
                        .border_color(if selected { accent_line() } else { line_soft() })
                        .cursor_pointer()
                        .tooltip(tooltip_for(label))
                        .hover(|style| style.border_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.push_undo();
                            this.project
                                .set_chroma(clip_id, true, Some(color), None, None);
                            this.mark_dirty(cx, true);
                            this.retrack_motion_if_calculated(clip_id, cx);
                            this.request_preview(false);
                            cx.notify();
                        })),
                );
            }
            chroma_section = chroma_section
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(heading("CHROMA KEY"))
                        .child(div().flex_1())
                        .child(
                            div()
                                .id(("chroma-toggle", id))
                                .h(px(20.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(if chroma_key { accent_soft() } else { ghost() })
                                .border_1()
                                .border_color(if chroma_key {
                                    accent_line()
                                } else {
                                    line_soft()
                                })
                                .cursor_pointer()
                                .text_xs()
                                .text_color(if chroma_key { rgb(ACCENT) } else { rgb(MUTED) })
                                .hover(|style| style.bg(ghost_hover()))
                                .child(if chroma_key { "On" } else { "Off" })
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    let enabled = this
                                        .project
                                        .clip(clip_id)
                                        .map(|(_, clip)| !clip.chroma_key)
                                        .unwrap_or(true);
                                    this.project.set_chroma(clip_id, enabled, None, None, None);
                                    this.mark_dirty(cx, true);
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                    this.request_preview(false);
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(div().text_xs().text_color(rgb(MUTED)).child("Key colour"))
                        .child(swatches)
                        .child(
                            div()
                                .id(("key-custom", id))
                                .h(px(20.))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded_md()
                                .bg(ghost())
                                .border_1()
                                .border_color(line_soft())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .hover(|style| style.bg(ghost_hover()))
                                .child(
                                    div()
                                        .w(px(12.))
                                        .h(px(12.))
                                        .rounded_sm()
                                        .bg(rgb(rgb_u32(key_color)))
                                        .border_1()
                                        .border_color(rgba(0xffffff33)),
                                )
                                .child("Custom…")
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.open_color_picker(ColorTarget::Chroma(clip_id), cx);
                                })),
                        ),
                )
                .child(
                    row("Tolerance")
                        .child(step_button(("key-tol-down", id), Icon::Minus).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let value = (key_tolerance - 0.02).max(0.0);
                                this.project.set_chroma(
                                    clip_id,
                                    chroma_key,
                                    None,
                                    Some(value),
                                    None,
                                );
                                this.mark_dirty(cx, true);
                                this.retrack_motion_if_calculated(clip_id, cx);
                                this.request_preview(false);
                                cx.notify();
                            }),
                        ))
                        .child(value_pill(format!("{:.0}%", key_tolerance * 100.0)))
                        .child(
                            step_button(("key-tol-up", id), Icon::Plus).on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    let value = (key_tolerance + 0.02).min(0.6);
                                    this.project.set_chroma(
                                        clip_id,
                                        chroma_key,
                                        None,
                                        Some(value),
                                        None,
                                    );
                                    this.mark_dirty(cx, true);
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                    this.request_preview(false);
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(
                    row("Softness")
                        .child(step_button(("key-soft-down", id), Icon::Minus).on_click(
                            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let value = (key_softness - 0.02).max(0.0);
                                this.project.set_chroma(
                                    clip_id,
                                    chroma_key,
                                    None,
                                    None,
                                    Some(value),
                                );
                                this.mark_dirty(cx, true);
                                this.retrack_motion_if_calculated(clip_id, cx);
                                this.request_preview(false);
                                cx.notify();
                            }),
                        ))
                        .child(value_pill(format!("{:.0}%", key_softness * 100.0)))
                        .child(
                            step_button(("key-soft-up", id), Icon::Plus).on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    let value = (key_softness + 0.02).min(0.6);
                                    this.project.set_chroma(
                                        clip_id,
                                        chroma_key,
                                        None,
                                        None,
                                        Some(value),
                                    );
                                    this.mark_dirty(cx, true);
                                    this.retrack_motion_if_calculated(clip_id, cx);
                                    this.request_preview(false);
                                    cx.notify();
                                },
                            )),
                        ),
                );
        }

        let properties = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(header)
            .child(source_section)
            .child(transform_section)
            .child(opacity_section)
            .child(audio_section)
            .child(fx_section)
            .child(animation_section);

        let sync_section = {
            let child_sync = clip.key_sync;
            let child_count = self.project.child_clips_of(clip_id).len();
            let master_name = child_sync
                .and_then(|sync| self.project.clip(sync.master).map(|(_, c)| c.name.clone()));
            let pending_master = self
                .key_sync_master
                .filter(|id| *id != clip_id)
                .and_then(|id| self.project.clip(id).map(|(_, c)| (id, c.name.clone())));
            let mode = child_sync
                .map(|sync| sync.mode)
                .or_else(|| {
                    self.project
                        .child_clips_of(clip_id)
                        .first()
                        .and_then(|id| self.project.clip(*id))
                        .and_then(|(_, c)| c.key_sync)
                        .map(|sync| sync.mode)
                })
                .unwrap_or(self.key_sync_mode);
            let mode_buttons = div()
                .flex()
                .gap_1()
                .children(KeySyncMode::ALL.iter().copied().map(|choice| {
                    let active = choice == mode;
                    div()
                        .id(("key-sync-mode", choice as usize))
                        .h(px(22.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(if active { accent_soft() } else { ghost() })
                        .border_1()
                        .border_color(if active { accent_line() } else { line_soft() })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if active { rgb(ACCENT) } else { rgb(MUTED) })
                        .hover(|style| style.bg(ghost_hover()))
                        .child(SharedString::from(choice.label()))
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            if choice == mode {
                                return;
                            }
                            this.push_undo();
                            if let Some(sync) =
                                this.project.clip(clip_id).and_then(|(_, c)| c.key_sync)
                            {
                                this.project.set_key_sync_at(
                                    clip_id,
                                    sync.master,
                                    choice,
                                    this.playhead,
                                );
                            }
                            if this.project.is_key_master(clip_id) {
                                this.project
                                    .set_key_sync_mode_at(clip_id, choice, this.playhead);
                            }
                            this.key_sync_mode = choice;
                            this.mark_dirty(cx, true);
                        }))
                        .into_any_element()
                }));
            let mut section = div().flex().flex_col().gap_1().child(heading("KEY SYNC"));
            if child_sync.is_some() {
                section = section
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(SharedString::from(format!(
                                "Child of {}",
                                master_name.clone().unwrap_or_else(|| "master".to_string())
                            ))),
                    )
                    .child(mode_buttons)
                    .child(
                        div()
                            .id("key-sync-unlink")
                            .h(px(22.))
                            .px_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                            .child("Unlink from master")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                this.project.clear_key_sync(clip_id);
                                this.mark_dirty(cx, true);
                            })),
                    );
            } else if child_count > 0 {
                section = section
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(GREEN))
                            .child(SharedString::from(format!(
                                "Master · {child_count} child clip(s)"
                            ))),
                    )
                    .child(mode_buttons)
                    .child(
                        div()
                            .id("key-sync-release")
                            .h(px(22.))
                            .px_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                            .child("Release all children")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                for child in this.project.child_clips_of(clip_id) {
                                    this.project.clear_key_sync(child);
                                }
                                this.mark_dirty(cx, true);
                            })),
                    );
            } else {
                section = section.child(
                    div()
                        .text_xs()
                        .text_color(rgb(FAINT))
                        .child("Standalone — link clips to share keys"),
                );
            }
            section = section.child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        div()
                            .id("key-sync-set-master")
                            .h(px(22.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded_md()
                            .bg(if self.key_sync_master == Some(clip_id) {
                                accent_soft()
                            } else {
                                ghost()
                            })
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if self.key_sync_master == Some(clip_id) {
                                rgb(ACCENT)
                            } else {
                                rgb(MUTED)
                            })
                            .hover(|style| style.bg(ghost_hover()))
                            .child("Set as master")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.key_sync_master = Some(clip_id);
                                this.project.clear_key_sync(clip_id);
                                this.status = "Key master set — select another clip and attach it"
                                    .to_string();
                                cx.notify();
                            })),
                    )
                    .when_some(pending_master.clone(), |el, (master, name)| {
                        el.child(
                            div()
                                .id("key-sync-attach")
                                .h(px(22.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(ghost())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(TEXT))
                                .hover(|style| style.bg(ghost_hover()))
                                .child(SharedString::from(format!("Attach to {name}")))
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    if this.project.set_key_sync_at(
                                        clip_id,
                                        master,
                                        this.key_sync_mode,
                                        this.playhead,
                                    ) {
                                        this.status = "Keys synced to master".to_string();
                                        this.mark_dirty(cx, true);
                                    } else {
                                        this.status = "Cannot link these clips".to_string();
                                        cx.notify();
                                    }
                                })),
                        )
                    }),
            );
            section
        };

        let mut key_body = div().flex().flex_col().gap_2();
        if keys.is_empty() {
            key_body = key_body
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(Icon::Info.el(12.).text_color(rgb(FAINT)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child("No keyframes yet"),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FAINT))
                        .child("Move the gizmo or add a key at the playhead."),
                );
        } else {
            let mut chips = div().flex().flex_wrap().gap_1();
            for (index, key) in keys.iter().enumerate() {
                let key_time = key.t;
                let active = (elapsed - key_time).abs() < 0.02;
                chips = chips.child(
                    div()
                        .id(("kf-chip", id * 100 + index))
                        .px_2()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .flex_none()
                        .bg(if active { accent_soft() } else { ghost() })
                        .border_1()
                        .border_color(if active { accent_line() } else { line_soft() })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if active { rgb(ACCENT) } else { rgb(TEXT) })
                        .hover(|style| style.bg(ghost_hover()))
                        .child(Icon::Keyframe.el(10.).text_color(rgb(VIOLET)))
                        .child(format!(
                            "{} · {:.0}%{}",
                            short_duration(key_time),
                            key.scale * 100.0,
                            if key.ease.is_linear() {
                                String::new()
                            } else {
                                format!(" · {}", key.ease.label())
                            }
                        ))
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            let start = this.project.clip(clip_id).map(|(_, clip)| clip.start);
                            if let Some(start) = start {
                                this.stop_playback();
                                this.playhead = start + key_time;
                                this.request_preview(false);
                            }
                            cx.notify();
                        })),
                );
            }
            key_body = key_body.child(chips);
        }
        key_body = key_body
            .child(sync_section)
            .child(heading("EASING"))
            .child(self.ease_dropdown(cx, key_ease, id))
            .child(div().text_xs().text_color(rgb(FAINT)).child(if has_key {
                "Curve of the key at the playhead"
            } else {
                "Curve used for the next key"
            }));
        key_body = key_body
            .child(
                row("")
                    .child(
                        div()
                            .id("kf-add-here")
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_md()
                            .bg(accent_soft())
                            .border_1()
                            .border_color(accent_line())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(Icon::Plus.el(11.))
                            .child("Key here")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.push_undo();
                                let elapsed = (this.playhead - clip_start).max(0.0);
                                this.project.add_transform_key(clip_id, elapsed);
                                this.mark_dirty(cx, true);
                            })),
                    )
                    .child(
                        div()
                            .id("kf-remove-here")
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_md()
                            .bg(ghost())
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|style| style.bg(ghost_hover()))
                            .child(Icon::Minus.el(11.))
                            .child("Key")
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                let elapsed = (this.playhead - clip_start).max(0.0);
                                if this.project.has_transform_key(clip_id, elapsed) {
                                    this.push_undo();
                                    this.project.remove_transform_key(clip_id, elapsed);
                                    this.mark_dirty(cx, true);
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .id("kf-clear")
                    .h(px(24.))
                    .px_2()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .bg(ghost())
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                    .child("Clear all keyframes")
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.push_undo();
                        this.project.clear_transform_keys(clip_id);
                        this.mark_dirty(cx, true);
                    })),
            );

        let motion_section = {
            let motion = clip.motion.clone();
            let tracking = self.motion_tracking.contains_key(&clip_id);
            let is_audio = clip.kind == MediaKind::Audio;
            let pinned = clip.pin;
            let pinned_target = pinned.and_then(|pin| {
                self.project
                    .clip(pin.target)
                    .map(|(_, c)| (pin, c.name.clone()))
            });
            let children = self.project.pinned_children_of(clip_id).len();
            let mut section = div()
                .flex()
                .flex_col()
                .gap_2()
                .child(heading("MOTION TRACKING"));
            if is_audio || clip.is_still() {
                section =
                    section.child(div().text_xs().text_color(rgb(FAINT)).child(if is_audio {
                        "Motion tracking needs a video clip"
                    } else {
                        "Stills can be pinned, but motion tracking needs video"
                    }));
            } else {
                let region_text = motion
                    .as_ref()
                    .map(|motion| {
                        format!(
                            "Area {:.0}%×{:.0}% at {:.0}%, {:.0}%",
                            motion.region.w * 100.0,
                            motion.region.h * 100.0,
                            motion.region.x * 100.0,
                            motion.region.y * 100.0
                        )
                    })
                    .unwrap_or_else(|| "No tracking area yet".to_string());
                let sample_count = motion.as_ref().map(|m| m.samples.len()).unwrap_or(0);
                let last = motion.as_ref().map(|m| m.last_time()).unwrap_or(0.0);
                let looping = clip.repeat && clip.source_duration > 0.001;
                section = section
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(SharedString::from(region_text)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if sample_count > 0 {
                                rgb(GREEN)
                            } else {
                                rgb(FAINT)
                            })
                            .child(if tracking {
                                "Calculating ahead of playback…".to_string()
                            } else if sample_count > 0 && looping {
                                format!(
                                    "{sample_count} samples · one {last:.1}s loop repeats for the clip"
                                )
                            } else if sample_count > 0 {
                                format!("{sample_count} samples · {last:.1}s tracked")
                            } else if motion.is_some() {
                                "Area ready — press Track motion".to_string()
                            } else {
                                "Draw an area on the camera to follow".to_string()
                            }),
                    );
                if let Some(motion) = &motion {
                    section = section
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(div().text_xs().text_color(rgb(MUTED)).child("Easing"))
                                .child(div().flex_1().child(self.motion_ease_dropdown(
                                    cx,
                                    motion.ease,
                                    id,
                                ))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(FAINT))
                                .child("All editor easings · applies to tracked movement and pinned transforms"),
                        );
                }
                let mut actions = div().flex().flex_wrap().gap_1();
                actions = actions.child(
                    div()
                        .id("motion-draw")
                        .h(px(23.))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .bg(if self.motion_draw_mode {
                            accent_soft()
                        } else {
                            ghost()
                        })
                        .border_1()
                        .border_color(if self.motion_draw_mode {
                            accent_line()
                        } else {
                            line_soft()
                        })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if self.motion_draw_mode {
                            rgb(ACCENT)
                        } else {
                            rgb(MUTED)
                        })
                        .hover(|style| style.bg(ghost_hover()))
                        .child(Icon::Adjust.el(11.))
                        .child(if self.motion_draw_mode {
                            "Cancel area"
                        } else {
                            "Draw area"
                        })
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.stop_playback();
                            this.motion_draw_mode = !this.motion_draw_mode;
                            this.inspector_tab = InspectorTab::Motion;
                            this.status = if this.motion_draw_mode {
                                "Drag on the camera to mark the area to follow".to_string()
                            } else {
                                "Motion area cancelled".to_string()
                            };
                            cx.stop_propagation();
                            cx.notify();
                        })),
                );
                actions = actions.child(
                    div()
                        .id("motion-track")
                        .h(px(23.))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .bg(if tracking { ghost() } else { accent_soft() })
                        .border_1()
                        .border_color(if tracking { line_soft() } else { accent_line() })
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if tracking { rgb(MUTED) } else { rgb(ACCENT) })
                        .hover(|style| style.bg(ghost_hover()))
                        .when(tracking, |el| {
                            el.child(Icon::Spinner.el(11.).with_transformation(
                                Transformation::rotate(radians(self.spinner_phase as f32 * 0.55)),
                            ))
                        })
                        .when(!tracking, |el| el.child(Icon::Bolt.el(11.)))
                        .child(if tracking {
                            "Tracking…"
                        } else {
                            "Track motion"
                        })
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            if !this.motion_tracking.contains_key(&clip_id) {
                                this.start_motion_tracking(clip_id, cx);
                            }
                        })),
                );
                actions = actions.child(
                    div()
                        .id("motion-clear")
                        .h(px(23.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(ghost())
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                        .child("Clear")
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.push_undo();
                            this.project.set_motion_track(clip_id, None);
                            this.mark_dirty(cx, true);
                        })),
                );
                section = section.child(actions);
            }
            section = section
                .child(heading("STICK TO POINT"))
                .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                            "Target: {} · {} pinned child(s)",
                            self.stick_target
                                .and_then(|id| self.project.clip(id).map(|(_, c)| c.name.clone()))
                                .unwrap_or_else(|| "none".to_string()),
                            children
                        )))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            div()
                                .id("stick-set-target")
                                .h(px(23.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(if self.stick_target == Some(clip_id) {
                                    accent_soft()
                                } else {
                                    ghost()
                                })
                                .cursor_pointer()
                                .text_xs()
                                .text_color(if self.stick_target == Some(clip_id) {
                                    rgb(ACCENT)
                                } else {
                                    rgb(MUTED)
                                })
                                .hover(|style| style.bg(ghost_hover()))
                                .child("Set stick target")
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.stick_target = Some(clip_id);
                                    this.status =
                                        "Stick target set — pick a point or use the tracked area"
                                            .to_string();
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("stick-pick-point")
                                .h(px(23.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(if self.stick_pick {
                                    accent_soft()
                                } else {
                                    ghost()
                                })
                                .cursor_pointer()
                                .text_xs()
                                .text_color(if self.stick_pick {
                                    rgb(ACCENT)
                                } else {
                                    rgb(MUTED)
                                })
                                .hover(|style| style.bg(ghost_hover()))
                                .child(if self.stick_pick {
                                    "Click a point…"
                                } else {
                                    "Pick point"
                                })
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.stick_pick = !this.stick_pick;
                                    this.inspector_tab = InspectorTab::Motion;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("stick-apply")
                                .h(px(23.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(
                                    if self.stick_target.is_some() && !self.selection.is_empty() {
                                        accent_soft()
                                    } else {
                                        ghost()
                                    },
                                )
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(ACCENT))
                                .hover(|style| style.bg(ghost_hover()))
                                .child("Stick selected")
                                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.stick_selected_to_target(cx);
                                })),
                        ),
                );
            if let Some((pin, name)) = pinned_target {
                section = section.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(GREEN))
                                .child(SharedString::from(format!("Stuck to {name}"))),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .child(
                                    div()
                                        .id("pin-follow-motion")
                                        .h(px(22.))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .rounded_md()
                                        .bg(if pin.follow_motion {
                                            accent_soft()
                                        } else {
                                            ghost()
                                        })
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(if pin.follow_motion {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(MUTED)
                                        })
                                        .child("Follow motion")
                                        .on_click(cx.listener(
                                            move |this, _: &gpui::ClickEvent, _, cx| {
                                                this.push_undo();
                                                this.project.set_pin_follow(
                                                    clip_id,
                                                    Some(!pin.follow_motion),
                                                    None,
                                                );
                                                this.mark_dirty(cx, true);
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .id("pin-follow-transform")
                                        .h(px(22.))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .rounded_md()
                                        .bg(if pin.follow_transform {
                                            accent_soft()
                                        } else {
                                            ghost()
                                        })
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(if pin.follow_transform {
                                            rgb(ACCENT)
                                        } else {
                                            rgb(MUTED)
                                        })
                                        .child("Follow transform")
                                        .on_click(cx.listener(
                                            move |this, _: &gpui::ClickEvent, _, cx| {
                                                this.push_undo();
                                                this.project.set_pin_follow(
                                                    clip_id,
                                                    None,
                                                    Some(!pin.follow_transform),
                                                );
                                                this.mark_dirty(cx, true);
                                            },
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .id("pin-unstick")
                                .h(px(22.))
                                .px_2()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .bg(ghost())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .hover(|style| style.bg(ghost_hover()).text_color(rgb(DANGER)))
                                .child("Unstick")
                                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.push_undo();
                                    this.project.unstick_clip(clip_id);
                                    this.mark_dirty(cx, true);
                                })),
                        ),
                );
            }
            section
        };

        let content = match self.inspector_tab {
            InspectorTab::Keyframes => key_body.into_any_element(),
            InspectorTab::Chroma => chroma_section.into_any_element(),
            InspectorTab::Motion => motion_section.into_any_element(),
            InspectorTab::Blur => self.blur_panel(cx),
            InspectorTab::Properties => properties.into_any_element(),
        };

        let body = self.inspector_body(rail, panel_header, content, cx);
        let scrollbar = self.inspector_scrollbar(cx);
        shell(body, scrollbar).into_any_element()
    }

    // ----------------------------------------------------------- colour picker

    fn open_color_picker(&mut self, target: ColorTarget, cx: &mut Context<Self>) {
        let (rgb, alpha, original_alpha, was_enabled) = match target {
            ColorTarget::Chroma(clip_id) => {
                let Some((_, clip)) = self.project.clip(clip_id) else {
                    return;
                };
                (clip.key_color, 1.0, 255, clip.chroma_key)
            }
            ColorTarget::Background => (
                self.project.background,
                self.project.background_alpha as f32 / 255.0,
                self.project.background_alpha,
                false,
            ),
        };
        let (hue, sat, val) = rgb_to_hsv(rgb);
        self.color_picker = Some(ColorPicker {
            target,
            hue,
            sat,
            val,
            alpha,
            original: rgb,
            original_alpha,
            default_before: (self.default_background, self.default_background_alpha),
            was_enabled,
            undo_pushed: false,
        });
        self.color_eyedropper = false;
        self.color_drag = None;
        self.picker_hover_pos = None;
        self.picker_hover_color = None;
        cx.notify();
    }

    fn live_apply_picker(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = self.color_picker.clone() else {
            return;
        };
        let color = hsv_to_rgb(picker.hue, picker.sat, picker.val);
        let alpha = (picker.alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        if !picker.undo_pushed {
            self.push_undo();
            if let Some(picker) = self.color_picker.as_mut() {
                picker.undo_pushed = true;
            }
        }
        match picker.target {
            ColorTarget::Chroma(clip_id) => {
                self.project
                    .set_chroma(clip_id, true, Some(color), None, None);
            }
            ColorTarget::Background => {
                self.project.background = color;
                self.project.background_alpha = alpha;
                self.default_background = color;
                self.default_background_alpha = alpha;
            }
        }
        self.mark_dirty(cx, false);
        self.request_preview(false);
        cx.notify();
    }

    fn set_picker_component(&mut self, index: usize, fraction: f32, cx: &mut Context<Self>) {
        if let Some(picker) = self.color_picker.as_mut() {
            match index {
                0 => picker.hue = fraction,
                1 => picker.sat = fraction,
                2 => picker.val = fraction,
                _ => picker.alpha = fraction,
            }
        }
        self.live_apply_picker(cx);
    }

    /// Read a pixel from the rendered preview at a window position.
    fn sample_preview_rgb(&self, position: gpui::Point<Pixels>) -> Option<[u8; 3]> {
        let frame = self.preview.as_ref()?;
        let dest = *self.preview_dest.borrow();
        let width = f32::from(dest.size.width);
        let height = f32::from(dest.size.height);
        if width < 1.0 || height < 1.0 {
            return None;
        }
        let fx = (f32::from(position.x) - f32::from(dest.origin.x)) / width;
        let fy = (f32::from(position.y) - f32::from(dest.origin.y)) / height;
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            return None;
        }
        let size = frame.size(0);
        let frame_w = size.width.0.max(1) as u32;
        let frame_h = size.height.0.max(1) as u32;
        let px = ((fx * frame_w as f32) as u32).min(frame_w - 1);
        let py = ((fy * frame_h as f32) as u32).min(frame_h - 1);
        let bytes = frame.as_bytes(0)?;
        let index = ((py as usize * frame_w as usize) + px as usize) * 4;
        if index + 3 >= bytes.len() {
            return None;
        }
        // BGRA from the compositor; skip fully transparent pixels.
        if bytes[index + 3] < 8 {
            return None;
        }
        Some([bytes[index + 2], bytes[index + 1], bytes[index]])
    }

    fn pick_color_from_view(
        &mut self,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(color) = self.sample_preview_rgb(position) else {
            return false;
        };
        let (hue, sat, val) = rgb_to_hsv(color);
        if let Some(picker) = self.color_picker.as_mut() {
            picker.hue = hue;
            picker.sat = sat;
            picker.val = val;
        }
        self.color_eyedropper = false;
        self.picker_hover_pos = None;
        self.picker_hover_color = None;
        self.live_apply_picker(cx);
        self.status = format!(
            "Colour sampled #{:02X}{:02X}{:02X}",
            color[0], color[1], color[2]
        );
        true
    }

    fn close_color_picker(&mut self, cancel: bool, cx: &mut Context<Self>) {
        let mut retrack_chroma = None;
        if let Some(picker) = self.color_picker.take() {
            let is_background = matches!(picker.target, ColorTarget::Background);
            if cancel {
                match picker.target {
                    ColorTarget::Chroma(clip_id) => {
                        self.project.set_chroma(
                            clip_id,
                            picker.was_enabled,
                            Some(picker.original),
                            None,
                            None,
                        );
                    }
                    ColorTarget::Background => {
                        self.project.background = picker.original;
                        self.project.background_alpha = picker.original_alpha;
                        self.default_background = picker.default_before.0;
                        self.default_background_alpha = picker.default_before.1;
                        self.save_layout();
                    }
                }
                self.mark_dirty(cx, false);
                self.request_preview(false);
            } else if is_background {
                self.save_layout();
            } else if let ColorTarget::Chroma(clip_id) = picker.target
                && picker.undo_pushed
            {
                retrack_chroma = Some(clip_id);
            }
        }
        self.color_eyedropper = false;
        self.color_drag = None;
        cx.notify();
        if let Some(clip_id) = retrack_chroma {
            self.retrack_motion_if_calculated(clip_id, cx);
        }
    }

    /// Floating swatch that follows the pointer while picking a key colour.
    fn color_pick_cursor(&self, viewport_w: f32, viewport_h: f32) -> AnyElement {
        let (Some(pos), Some(color)) = (self.picker_hover_pos, self.picker_hover_color) else {
            return div().into_any_element();
        };
        let size = 46.0;
        let x = (f32::from(pos.x) + 18.0)
            .min(viewport_w - size - 6.0)
            .max(6.0);
        let y = (f32::from(pos.y) + 18.0)
            .min(viewport_h - size - 34.0)
            .max(6.0);
        div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(size))
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .child(
                div()
                    .w(px(size))
                    .h(px(size))
                    .rounded_full()
                    .bg(rgb(rgb_u32(color)))
                    .border_2()
                    .border_color(rgb(0xffffff))
                    .shadow_lg(),
            )
            .child(
                div()
                    .px_1p5()
                    .py(px(1.))
                    .rounded_md()
                    .bg(with_alpha(PANEL, 0xf2))
                    .border_1()
                    .border_color(line_soft())
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(format!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2])),
            )
            .into_any_element()
    }

    fn color_slider_row(
        &self,
        cx: &mut Context<Self>,
        index: usize,
        label: &'static str,
        fraction: f32,
    ) -> Div {
        let (hue, sat, val) = self
            .color_picker
            .as_ref()
            .map(|picker| (picker.hue, picker.sat, picker.val))
            .unwrap_or((0.0, 1.0, 1.0));
        let bounds_store = self.color_slider_bounds.clone();
        let gradient = canvas(
            move |bounds, _, _| {
                bounds_store.borrow_mut()[index] = bounds;
            },
            move |bounds, _, window, _| {
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let width = f32::from(bounds.size.width).max(1.0);
                let height = f32::from(bounds.size.height).max(1.0);
                let steps = 72usize;
                for step in 0..steps {
                    let t = step as f32 / (steps - 1) as f32;
                    let color = match index {
                        0 => hsv_to_rgb(t, 1.0, 1.0),
                        1 => hsv_to_rgb(hue, t, val),
                        2 => hsv_to_rgb(hue, sat, t),
                        _ => hsv_to_rgb(hue, sat, val),
                    };
                    let x = x0 + width * step as f32 / steps as f32;
                    let strip = Bounds {
                        origin: point(px(x), px(y0)),
                        size: size(px(width / steps as f32 + 1.0), px(height)),
                    };
                    if index == 3 {
                        // Checkerboard underneath so alpha reads clearly.
                        let checker = if (step / 9) % 2 == 0 {
                            CHECKER_A
                        } else {
                            CHECKER_B
                        };
                        window.paint_quad(quad(
                            strip,
                            px(0.),
                            rgb(checker),
                            px(0.),
                            rgba(0x00000000),
                            Default::default(),
                        ));
                    }
                    let alpha = if index == 3 {
                        (t * 255.0).round() as u32
                    } else {
                        255
                    };
                    window.paint_quad(quad(
                        strip,
                        px(0.),
                        rgba((rgb_u32(color) << 8) | alpha),
                        px(0.),
                        rgba(0x00000000),
                        Default::default(),
                    ));
                }
            },
        )
        .absolute()
        .left_0()
        .top_0()
        .size_full();
        let thumb = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let width = f32::from(bounds.size.width).max(1.0);
                let height = f32::from(bounds.size.height).max(1.0);
                let x = x0 + width * fraction.clamp(0.0, 1.0);
                window.paint_quad(quad(
                    Bounds {
                        origin: point(px(x - 5.0), px(y0 + 1.0)),
                        size: size(px(10.0), px(height - 2.0)),
                    },
                    px(5.),
                    rgb(0xffffff),
                    px(1.5),
                    rgb(BG_STAGE),
                    Default::default(),
                ));
            },
        )
        .absolute()
        .left_0()
        .top_0()
        .size_full();
        let readout = if index == 0 {
            format!("{:.0}°", fraction * 360.0)
        } else {
            format!("{:.0}%", fraction * 100.0)
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(14.))
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child(label),
            )
            .child(
                div()
                    .id(("color-slider", index))
                    .flex_1()
                    .h(px(18.))
                    .relative()
                    .cursor_pointer()
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(4.))
                            .h(px(10.))
                            .rounded_full()
                            .overflow_hidden()
                            .child(gradient),
                    )
                    .child(thumb)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            let bounds = this.color_slider_bounds.borrow()[index];
                            let width = f32::from(bounds.size.width);
                            if width > 0.5 {
                                let fraction = ((f32::from(event.position.x)
                                    - f32::from(bounds.origin.x))
                                    / width)
                                    .clamp(0.0, 1.0);
                                this.set_picker_component(index, fraction, cx);
                                this.color_drag = Some(index);
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .w(px(40.))
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(readout),
            )
    }

    fn color_picker_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(picker) = self.color_picker.clone() else {
            return div().into_any_element();
        };
        let color = hsv_to_rgb(picker.hue, picker.sat, picker.val);
        let alpha_pct = (picker.alpha * 100.0).round() as u32;
        let is_background = matches!(picker.target, ColorTarget::Background);
        let picking = self.color_eyedropper;
        if picking && !is_background {
            // The dialog disappears; a swatch that follows the pointer previews
            // the colour under it and a click applies it.
            return div()
                .absolute()
                .left_0()
                .top_0()
                .size_full()
                .cursor_crosshair()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        this.pick_color_from_view(event.position, cx);
                        cx.stop_propagation();
                    }),
                )
                .into_any_element();
        }

        let mut sliders = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.color_slider_row(cx, 0, "H", picker.hue))
            .child(self.color_slider_row(cx, 1, "S", picker.sat))
            .child(self.color_slider_row(cx, 2, "V", picker.val));
        if is_background {
            sliders = sliders.child(self.color_slider_row(cx, 3, "A", picker.alpha));
        }

        let presets_list: &[(&str, [u8; 3], u8)] = if is_background {
            &[
                ("Black", [0, 0, 0], 255),
                ("White", [255, 255, 255], 255),
                ("Slate", [10, 11, 14], 255),
                ("Clear", [0, 0, 0], 0),
            ]
        } else {
            &[
                ("Green", [0, 177, 64], 255),
                ("Blue", [0, 71, 187], 255),
                ("Magenta", [187, 0, 187], 255),
                ("Black", [0, 0, 0], 255),
            ]
        };
        let mut presets = div().flex().items_center().gap_1p5();
        for (index, (label, preset, preset_alpha)) in presets_list.iter().enumerate() {
            let preset = *preset;
            let preset_alpha = *preset_alpha;
            presets = presets.child(
                div()
                    .id(("picker-preset", index))
                    .w(px(22.))
                    .h(px(22.))
                    .rounded_sm()
                    .bg(rgba((rgb_u32(preset) << 8) | preset_alpha as u32))
                    .border_1()
                    .border_color(line_soft())
                    .cursor_pointer()
                    .tooltip(tooltip_for(label))
                    .hover(|style| style.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        let (hue, sat, val) = rgb_to_hsv(preset);
                        if let Some(picker) = this.color_picker.as_mut() {
                            picker.hue = hue;
                            picker.sat = sat;
                            picker.val = val;
                            if is_background {
                                picker.alpha = preset_alpha as f32 / 255.0;
                            }
                        }
                        this.live_apply_picker(cx);
                    })),
            );
        }

        let mut header_actions = div().flex().items_center().gap_2();
        if !is_background {
            header_actions = header_actions.child(
                div()
                    .id("pick-from-view")
                    .h(px(28.))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded_full()
                    .bg(if picking { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(if picking { accent_line() } else { line_soft() })
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if picking { rgb(ACCENT) } else { rgb(MUTED) })
                    .hover(|style| style.bg(ghost_hover()))
                    .child(Icon::ColorPicker.el(13.).text_color(if picking {
                        rgb(ACCENT)
                    } else {
                        rgb(MUTED)
                    }))
                    .child(if picking {
                        "Click the view…"
                    } else {
                        "Pick from view"
                    })
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.color_eyedropper = !this.color_eyedropper;
                        this.picker_hover_pos = None;
                        this.picker_hover_color = None;
                        this.status = if this.color_eyedropper {
                            "Pick a colour from the view — click to apply".to_string()
                        } else {
                            "Colour picking cancelled".to_string()
                        };
                        cx.notify();
                    })),
            );
        }

        let title = if is_background {
            "Composition background"
        } else {
            "Chroma key colour"
        };
        let subtitle = if is_background {
            format!(
                "#{:02X}{:02X}{:02X} · {alpha_pct}% opaque · used for preview and export",
                color[0], color[1], color[2]
            )
        } else {
            format!(
                "#{:02X}{:02X}{:02X} · keyed pixels become transparent",
                color[0], color[1], color[2]
            )
        };

        div()
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, if picking { 0x00 } else { 0xe8 }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    if this.color_eyedropper {
                        this.pick_color_from_view(event.position, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("color-picker-card")
                    .w(px(400.))
                    .max_w_full()
                    .max_h_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_2xl()
                    .bg(rgb(PANEL))
                    .opacity(if picking { 0.35 } else { 1.0 })
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .bg(accent_soft())
                                    .child(Icon::Palette.el(15.).text_color(rgb(ACCENT))),
                            )
                            .child(div().text_lg().text_color(rgb(TEXT)).child(title))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("color-close")
                                    .w(px(26.))
                                    .h(px(26.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()).text_color(rgb(TEXT)))
                                    .child(Icon::Close.el(14.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.close_color_picker(false, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(64.))
                                    .h(px(40.))
                                    .rounded_lg()
                                    .bg(rgba(
                                        (rgb_u32(color) << 8)
                                            | (picker.alpha * 255.0).round().clamp(0.0, 255.0)
                                                as u32,
                                    ))
                                    .border_1()
                                    .border_color(line_soft()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_xs().text_color(rgb(FAINT)).child(subtitle))
                                    .child(div().text_xs().text_color(rgb(MUTED)).child(
                                        if is_background {
                                            "Pick any colour, including transparency"
                                        } else {
                                            "Drag the sliders or sample the camera view"
                                        },
                                    )),
                            ),
                    )
                    .when(!is_background, |el| el.child(header_actions))
                    .child(sliders)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(FAINT)).child("Presets"))
                            .child(presets),
                    )
                    .when(picking, |el| {
                        el.child(
                            div().text_xs().text_color(rgb(ACCENT)).child(
                                "Click anywhere in the composition view to sample that colour",
                            ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("color-cancel")
                                    .h(px(30.))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child("Cancel")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.close_color_picker(true, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("color-apply")
                                    .h(px(30.))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(rgb(ACCENT))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(INK))
                                    .hover(|style| style.bg(rgb(ACCENT_HI)))
                                    .child(Icon::Check.el(12.).text_color(rgb(INK)))
                                    .child("Apply")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.close_color_picker(false, cx);
                                    })),
                            ),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    ),
            )
            .into_any_element()
    }

    /// Detail panel for the cache counter: what every cached asset costs in
    /// memory, next to the size of its file. Shown while the pointer rests on
    /// the counter (or on the panel) and scrolls when the list is long.
    fn cache_details_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if !(self.cache_hover_label || self.cache_hover_panel) {
            return div().into_any_element();
        }
        let cached: usize = self.cache_footprints.iter().map(|entry| entry.cached).sum();
        let files: u64 = self.cache_footprints.iter().map(|entry| entry.file).sum();
        let rows: Vec<AnyElement> = self
            .cache_footprints
            .iter()
            .map(|entry| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .child(SharedString::from(entry.name.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(format_bytes(entry.cached as u64)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(84.))
                            .text_xs()
                            .text_right()
                            .text_color(rgb(FAINT))
                            .child(format!("of {}", format_bytes(entry.file))),
                    )
                    .into_any_element()
            })
            .collect();
        let empty = rows.is_empty();
        div()
            .id("cache-details")
            .absolute()
            // Sit flush against the status bar and wide enough to cover the
            // counter, so the pointer can travel from one to the other without
            // crossing a gap (which would close the panel).
            .bottom(px(22.))
            .right(px(10.))
            .w(px(470.))
            .max_h(px(340.))
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded_lg()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(line_soft())
            .shadow_lg()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.cache_hover_panel != *hovered {
                    this.cache_hover_panel = *hovered;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(TEXT)).child("Asset cache"))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                        "{} in memory · {} on disk",
                        format_bytes(cached as u64),
                        format_bytes(files)
                    ))),
            )
            .child(
                div()
                    .id("cache-details-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .overflow_y_scroll()
                    .scrollbar_width(px(6.))
                    .track_scroll(&self.cache_details_scroll)
                    .when(empty, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(rgb(FAINT))
                                .child("No assets cached yet"),
                        )
                    })
                    .children(rows),
            )
            .into_any_element()
    }

    fn status_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let error = self.error.clone();
        let pending = self.pending_assets.len();
        let busy = pending > 0;
        let status = if busy {
            format!("Caching {pending} asset(s)…")
        } else {
            self.status.clone()
        };
        let badge = self.hw_badge.clone();
        let cache_count = self.assets.len();
        let dot_color = if error.is_some() {
            DANGER
        } else if busy {
            AMBER
        } else {
            ACCENT
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .h(px(STATUSBAR_H))
            .bg(rgb(BG))
            .border_t_1()
            .border_color(line_soft())
            .child(if busy {
                Icon::Spinner
                    .el(12.)
                    .text_color(rgb(AMBER))
                    .into_any_element()
            } else if error.is_some() {
                Icon::Warning
                    .el(12.)
                    .text_color(rgb(DANGER))
                    .into_any_element()
            } else {
                Icon::Success
                    .el(12.)
                    .text_color(rgb(GREEN))
                    .into_any_element()
            })
            .child(div().w(px(5.)).h(px(5.)).rounded_full().bg(rgb(dot_color)))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(SharedString::from(status)),
            )
            .when_some(error, |el, err| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(Icon::Warning.el(12.).text_color(rgb(DANGER)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(DANGER))
                                .child(SharedString::from(err)),
                        ),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .id("cache-status")
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .cursor_default()
                    .when(self.cache_hover_label, |el| el.bg(ghost()))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if this.cache_hover_label != *hovered {
                            this.cache_hover_label = *hovered;
                            if *hovered {
                                this.cache_details_scroll.set_offset(point(px(0.), px(0.)));
                                this.cache_footprints = this.assets.footprints();
                            }
                            cx.notify();
                        }
                    }))
                    .child(Icon::Database.el(12.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(format!("{cache_count} cached")),
                    ),
            )
            .child(div().w(px(1.)).h(px(12.)).bg(line_soft()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(Icon::Cpu.el(12.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child(SharedString::from(badge)),
                    ),
            )
            .into_any_element()
    }

    fn context_menu_view(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(menu) = self.context_menu else {
            return div().into_any_element();
        };
        let Some((_, clip)) = self.project.clip(menu.clip) else {
            self.context_menu = None;
            return div().into_any_element();
        };
        let clip_id = menu.clip;
        let name = clip.name.clone();
        let has_audio = clip.has_audio;
        let visual = clip.kind != MediaKind::Audio;
        let gain = clip.gain;
        let opacity = clip.opacity;
        let repeat = clip.repeat;
        let fit = clip.fit;
        let missing = self.missing_assets.contains(&clip.path);

        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let x = menu.x.clamp(8.0, (vw - 230.0).max(8.0));
        let y = menu.y.clamp(8.0, (vh - 420.0).max(8.0));

        let item = |label: String, index: usize, icon: Icon| {
            div()
                .id(("ctx-item", index))
                .w_full()
                .px_2()
                .py_1p5()
                .flex()
                .items_center()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|style| style.bg(accent_soft()))
                .text_xs()
                .text_color(rgb(TEXT))
                .child(icon.el(13.).text_color(rgb(MUTED)))
                .child(SharedString::from(label))
        };
        let separator = || div().w_full().h(px(1.)).bg(line_soft()).my_1();

        let split = item("Split at playhead".into(), 0, Icon::Split).on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.split(cx);
            }),
        );
        let duplicate = item("Duplicate".into(), 1, Icon::Duplicate).on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.push_undo();
                this.project.duplicate_clip(clip_id);
                this.mark_dirty(cx, true);
            }),
        );
        let replace = item(
            if missing {
                "Locate missing media…".to_string()
            } else {
                "Replace media…".to_string()
            },
            10,
            Icon::Replace,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.dialog_replace_media(clip_id);
                cx.notify();
            }),
        );
        let delete = item("Delete".into(), 2, Icon::Trash).on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.delete_selected(cx);
            }),
        );
        let loop_item = item(
            if repeat {
                "Repeat: on".to_string()
            } else {
                "Repeat: off".to_string()
            },
            3,
            Icon::Loop,
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.push_undo();
                this.project.toggle_repeat(clip_id);
                this.mark_dirty(cx, true);
            }),
        );
        let fit_item = item(format!("Fit: {}", fit.label()), 4, Icon::AspectRatio).on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                this.cycle_fit(cx);
            }),
        );

        let mut panel = div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(214.))
            .flex()
            .flex_col()
            .gap(px(1.))
            .p_1()
            .id("context-menu")
            .max_h(px(420.))
            .overflow_y_scroll()
            .rounded_xl()
            .bg(with_alpha(PANEL_2, 0xfa))
            .border_1()
            .border_color(line())
            .shadow_lg()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(rgb(FAINT))
                    .child(Icon::Layers.el(11.).text_color(rgb(FAINT)))
                    .child(div().truncate().child(SharedString::from(name))),
            )
            .child(split)
            .child(duplicate)
            .child(replace)
            .child(delete)
            .child(separator())
            .child(loop_item)
            .child(fit_item);

        if has_audio {
            panel = panel
                .child(separator())
                .child(item("Volume −10%".into(), 5, Icon::Minus).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.context_menu = None;
                        this.push_undo();
                        this.project.set_gain(clip_id, gain - 0.1);
                        this.mark_dirty(cx, true);
                    }),
                ))
                .child(item("Volume +10%".into(), 6, Icon::Plus).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.context_menu = None;
                        this.push_undo();
                        this.project.set_gain(clip_id, gain + 0.1);
                        this.mark_dirty(cx, true);
                    }),
                ))
                .child(
                    item(
                        if gain <= 0.001 {
                            "Unmute".to_string()
                        } else {
                            "Mute".to_string()
                        },
                        7,
                        if gain <= 0.001 {
                            Icon::Volume
                        } else {
                            Icon::Mute
                        },
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            this.context_menu = None;
                            this.push_undo();
                            let next = if gain > 0.001 { 0.0 } else { 1.0 };
                            this.project.set_gain(clip_id, next);
                            this.mark_dirty(cx, true);
                        }),
                    ),
                );
        }
        if visual {
            panel = panel
                .child(separator())
                .child(item("Opacity −10%".into(), 8, Icon::Minus).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.context_menu = None;
                        this.push_undo();
                        this.project.set_opacity(clip_id, opacity - 0.1);
                        this.mark_dirty(cx, true);
                    }),
                ))
                .child(item("Opacity +10%".into(), 9, Icon::Plus).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.context_menu = None;
                        this.push_undo();
                        this.project.set_opacity(clip_id, opacity + 0.1);
                        this.mark_dirty(cx, true);
                    }),
                ));
        }

        panel.into_any_element()
    }

    fn apply_keybinds(&mut self, cx: &mut Context<Self>) {
        cx.clear_key_bindings();
        let mut bindings: Vec<KeyBinding> = self
            .keybinds
            .iter()
            .filter(|(_, combo)| !combo.trim().is_empty())
            .map(|(action, combo)| action.binding(combo))
            .collect();
        // Friendly aliases that predate the keybinds menu.
        let delete = self
            .keybinds
            .iter()
            .find(|(action, _)| *action == BindAction::Delete)
            .map(|(_, combo)| combo.as_str())
            .unwrap_or("delete");
        if delete != "backspace" {
            bindings.push(KeyBinding::new("backspace", DeleteClip, None));
        }
        let redo = self
            .keybinds
            .iter()
            .find(|(action, _)| *action == BindAction::Redo)
            .map(|(_, combo)| combo.as_str())
            .unwrap_or("ctrl-y");
        if redo != "ctrl-y" {
            bindings.push(KeyBinding::new("ctrl-y", Redo, None));
        }
        cx.bind_keys(bindings);
    }

    fn message_box_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(message) = self.message_box.as_ref() else {
            return div().into_any_element();
        };
        let title = message.title.clone();
        let body = message.body.clone();
        let mut lines = div().flex().flex_col().gap_1();
        for line in body.lines() {
            lines = lines.child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(SharedString::from(line.to_string())),
            );
        }
        div()
            .id("message-box-backdrop")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xcc))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.message_box = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_xl()
                    .bg(glass_strong(0xfa))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::Warning.el(16.).text_color(rgb(AMBER)))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(TEXT))
                                    .child(SharedString::from(title)),
                            ),
                    )
                    .child(lines)
                    .child(
                        div().flex().justify_end().child(
                            div()
                                .id("message-ok")
                                .px_4()
                                .py_1()
                                .rounded_md()
                                .bg(accent_soft())
                                .border_1()
                                .border_color(accent_line())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(ACCENT))
                                .hover(|style| style.bg(ghost_hover()))
                                .child("OK")
                                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.message_box = None;
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn keybinds_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = div().flex().flex_col().gap(px(2.));
        let entries = self.keybinds.clone();
        for (index, (action, combo)) in entries.iter().enumerate() {
            let capturing = self.keybind_capture == Some(index);
            let label = action.label();
            let combo_text = if capturing {
                "Press a key…".to_string()
            } else if combo.trim().is_empty() {
                "Unassigned".to_string()
            } else {
                combo
                    .replace("ctrl", "Ctrl")
                    .replace("shift", "Shift")
                    .replace("alt", "Alt")
                    .replace("cmd", "Cmd")
            };
            let default = action.default_combo().to_string();
            rows = rows.child(
                div()
                    .id(("keybind-row", index))
                    .h(px(30.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .bg(if capturing {
                        accent_soft()
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(|style| style.bg(ghost_hover()))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(label))
                    .child(div().flex_1())
                    .child(
                        div()
                            .px_2()
                            .py(px(2.))
                            .rounded_sm()
                            .bg(if capturing { accent_soft() } else { ghost() })
                            .border_1()
                            .border_color(if capturing {
                                accent_line()
                            } else {
                                line_soft()
                            })
                            .text_color(if capturing { rgb(ACCENT) } else { rgb(MUTED) })
                            .child(SharedString::from(combo_text)),
                    )
                    .child(
                        div()
                            .id(("keybind-reset", index))
                            .w(px(22.))
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(ghost_hover()).text_color(rgb(ACCENT)))
                            .text_color(rgb(FAINT))
                            .child(Icon::Rotate.el(11.))
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(entry) = this.keybinds.get_mut(index) {
                                    entry.1 = default.clone();
                                }
                                save_keybinds(&this.keybinds);
                                this.apply_keybinds(cx);
                                cx.notify();
                            })),
                    )
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.keybind_capture = Some(index);
                        cx.notify();
                    })),
            );
        }
        div()
            .id("keybinds-dialog")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xC8))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.keybind_capture = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(520.))
                    .max_h(px(680.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_xl()
                    .bg(glass_strong(0xfa))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::Bolt.el(14.).text_color(rgb(ACCENT)))
                            .child(div().text_sm().text_color(rgb(TEXT)).child("Keybinds"))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("keybinds-reset-all")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(ghost())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child("Reset all")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        for entry in &mut this.keybinds {
                                            entry.1 = entry.0.default_combo().to_string();
                                        }
                                        save_keybinds(&this.keybinds);
                                        this.apply_keybinds(cx);
                                        this.status = "Keybinds reset to defaults".to_string();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("keybinds-close")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(ghost_hover()))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Close.el(12.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.show_keybinds = false;
                                        this.keybind_capture = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child("Click a binding, then press the new key combo. Esc cancels."),
                    )
                    .child(
                        div()
                            .id("keybinds-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .max_h(px(560.))
                            .overflow_y_scroll()
                            .track_scroll(&self.keybind_scroll)
                            .child(rows),
                    ),
            )
            .into_any_element()
    }

    /// Consent and status for optional OS integration.
    fn integration_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let status = crate::integration::status();
        let file_assoc = self.integration_file_assoc;
        let thumbnails = self.integration_thumbnail;
        let message = self.integration_message.clone();
        let toggle = |id: &'static str, on: bool, installed: bool| {
            div()
                .id(id)
                .h(px(26.))
                .px_3()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded_full()
                .bg(if on { accent_soft() } else { ghost() })
                .border_1()
                .border_color(if on { accent_line() } else { line_soft() })
                .cursor_pointer()
                .text_xs()
                .text_color(if on { rgb(ACCENT) } else { rgb(MUTED) })
                .child(if on {
                    Icon::Check.el(11.)
                } else {
                    Icon::Close.el(11.)
                })
                .child(if on { "Install" } else { "Skip" })
                .when(installed, |el| {
                    el.child(div().text_xs().text_color(rgb(GREEN)).child("installed"))
                })
        };
        div()
            .id("integration-backdrop")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xe8))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.dismiss_integration(cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("integration-card")
                    .w(px(600.))
                    .max_h(px(680.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_2xl()
                    .bg(glass(0xf7))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::Settings.el(15.).text_color(rgb(ACCENT)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_lg()
                                            .text_color(rgb(TEXT))
                                            .child("System integration"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .child("Optional · you can change this later in File → System Integration"),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("integration-close-x")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(ghost_hover()))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Close.el(12.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.dismiss_integration(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(crate::integration::platform_note()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded_lg()
                            .bg(with_alpha(PANEL_2, 0x88))
                            .border_1()
                            .border_color(line_soft())
                            .child(Icon::Folder.el(15.).text_color(rgb(ACCENT)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(TEXT))
                                            .child("Open .qdit files by double-clicking"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(FAINT))
                                            .child("Register Qdit as the default handler for .qdit projects."),
                                    ),
                            )
                            .child(toggle("integration-files", file_assoc, status.file_association).on_click(
                                cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.integration_file_assoc = !this.integration_file_assoc;
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded_lg()
                            .bg(with_alpha(PANEL_2, 0x88))
                            .border_1()
                            .border_color(line_soft())
                            .child(Icon::Photo.el(15.).text_color(rgb(AMBER)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(TEXT))
                                            .child("Thumbnail previews in your file manager"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(FAINT))
                                            .child("Install the handler that reads the BMP first frame embedded in .qdit files."),
                                    ),
                            )
                            .child(toggle("integration-thumbs", thumbnails, status.thumbnail_handler).on_click(
                                cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.integration_thumbnail = !this.integration_thumbnail;
                                    cx.notify();
                                }),
                            )),
                    )
                    .when_some(message, |el, message| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(if message.contains("Could not") {
                                    rgb(DANGER)
                                } else {
                                    rgb(GREEN)
                                })
                                .child(SharedString::from(message)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child("You can run this again from the File menu"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("integration-uninstall")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .bg(with_alpha(DANGER, 0x18))
                                    .border_1()
                                    .border_color(with_alpha(DANGER, 0x66))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(DANGER))
                                    .hover(|style| style.bg(with_alpha(DANGER, 0x28)))
                                    .child("Uninstall all")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.uninstall_integration(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("integration-not-now")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child("Not now")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.dismiss_integration(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("integration-apply")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(rgb(ACCENT))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(INK))
                                    .hover(|style| style.bg(rgb(ACCENT_HI)))
                                    .child(Icon::Check.el(12.).text_color(rgb(INK)))
                                    .child("Apply selected")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.apply_integration(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn dismiss_integration(&mut self, cx: &mut Context<Self>) {
        self.integration_prompted = true;
        self.show_integration = false;
        self.integration_message = None;
        self.save_layout();
        cx.notify();
    }

    fn apply_integration(&mut self, cx: &mut Context<Self>) {
        self.integration_prompted = true;
        self.save_layout();
        let mut messages: Vec<String> = Vec::new();
        let mut failed = false;
        if self.integration_file_assoc {
            match crate::integration::install_file_association() {
                Ok(()) => messages.push("File association installed.".to_string()),
                Err(err) => {
                    failed = true;
                    messages.push(format!("Could not install file association: {err}"));
                }
            }
        }
        if self.integration_thumbnail {
            match crate::integration::install_thumbnail_handler() {
                Ok(()) => messages.push("Thumbnail handler installed.".to_string()),
                Err(err) => {
                    failed = true;
                    messages.push(format!("Could not install thumbnail handler: {err}"));
                }
            }
        }
        let status = crate::integration::status();
        self.integration_file_assoc = !status.file_association;
        self.integration_thumbnail = !status.thumbnail_handler;
        self.integration_message = Some(if messages.is_empty() {
            "Nothing selected.".to_string()
        } else {
            messages.join(" ")
        });
        self.status = if failed {
            "System integration failed".to_string()
        } else {
            "System integration updated".to_string()
        };
        self.save_layout();
        cx.notify();
    }

    fn uninstall_integration(&mut self, cx: &mut Context<Self>) {
        self.integration_prompted = true;
        self.save_layout();
        match crate::integration::uninstall_integrations() {
            Ok(message) => {
                self.integration_message = Some(message);
                self.status = "System integration removed".to_string();
            }
            Err(err) => {
                self.integration_message = Some(format!("Could not remove integration: {err}"));
                self.status = "System integration removal failed".to_string();
            }
        }
        let status = crate::integration::status();
        self.integration_file_assoc = !status.file_association;
        self.integration_thumbnail = !status.thumbnail_handler;
        self.save_layout();
        cx.notify();
    }

    /// Read-only inspector for any project file picked from disk.
    fn project_viewer_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(viewer) = self.project_viewer.as_ref() else {
            return div().into_any_element();
        };
        let path = viewer.path.clone();
        let path_label = friendly_path(&path);
        let format_label = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                if ext.eq_ignore_ascii_case("json") {
                    "Legacy JSON"
                } else {
                    "Binary .qdit"
                }
            })
            .unwrap_or("Unknown");
        let thumbnail = viewer.thumbnail.clone();
        let thumbnail_bytes = viewer.thumbnail_bytes;
        let project = &viewer.project;
        let name = project.name.clone();
        let version = project.version;
        let (output_w, output_h) = project.output_size();
        let (crop_x, crop_y, crop_w, crop_h) = project.crop_pixels();
        let duration = short_duration(project.duration());
        let track_count = project.tracks.len();
        let video_tracks = project
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .count();
        let audio_tracks = track_count.saturating_sub(video_tracks);
        let clip_count: usize = project.tracks.iter().map(|track| track.clips.len()).sum();
        let media_count = project.media_paths().len();
        let blur_keys = project.blur_keys.len();
        let background = project.background;
        let alpha = project.background_alpha;
        let cull = project.cull_offscreen;
        let fps = fps_text(project.fps);
        let sample_rate = project.sample_rate;
        let mut track_rows: Vec<AnyElement> = Vec::new();
        for track in &project.tracks {
            let kind = match track.kind {
                TrackKind::Video => "video",
                TrackKind::Audio => "audio",
            };
            let mut flags = Vec::new();
            if track.muted {
                flags.push("muted");
            }
            if track.hidden {
                flags.push("hidden");
            }
            if track.solo {
                flags.push("solo");
            }
            if track.locked {
                flags.push("locked");
            }
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" · {}", flags.join(" · "))
            };
            let mut clips = div().flex().flex_col().gap_1().pl(px(10.));
            for clip in &track.clips {
                let clip_kind = match clip.kind {
                    MediaKind::Video => "video",
                    MediaKind::Audio => "audio",
                    MediaKind::Image => "image",
                };
                clips =
                    clips.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .truncate()
                                    .child(SharedString::from(clip.name.clone())),
                            )
                            .child(div().text_xs().text_color(rgb(FAINT)).child(
                                SharedString::from(format!(
                                    "{clip_kind} · {} + {}",
                                    short_duration(clip.start),
                                    short_duration(clip.duration)
                                )),
                            ))
                            .when(clip.keys.len() > 0, |el| {
                                el.child(
                                    div().text_xs().text_color(rgb(VIOLET)).child(
                                        SharedString::from(format!("{} keys", clip.keys.len())),
                                    ),
                                )
                            }),
                    );
            }
            track_rows.push(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(with_alpha(PANEL_2, 0x66))
                    .border_1()
                    .border_color(line_soft())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .child(SharedString::from(track.name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if track.kind == TrackKind::Audio {
                                        rgb(GREEN)
                                    } else {
                                        rgb(CYAN)
                                    })
                                    .child(SharedString::from(format!(
                                        "{kind} · {} clips{flags}",
                                        track.clips.len()
                                    ))),
                            ),
                    )
                    .child(clips)
                    .into_any_element(),
            );
        }

        let label = |text: &'static str| {
            div()
                .w(px(112.))
                .flex_none()
                .text_xs()
                .text_color(rgb(MUTED))
                .child(text)
        };
        let note = |text: String| {
            div()
                .text_xs()
                .text_color(rgb(FAINT))
                .child(SharedString::from(text))
        };
        let meta_row = |name: &'static str, value: String| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(label(name))
                .child(note(value))
        };
        let section =
            |text: &'static str| div().pt_2().text_xs().text_color(rgb(FAINT)).child(text);

        let thumbnail_el: AnyElement = match thumbnail {
            Some(image) => div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .w(px(288.))
                        .rounded_md()
                        .overflow_hidden()
                        .border_1()
                        .border_color(line_soft())
                        .child(
                            img(ImageSource::Render(image))
                                .object_fit(ObjectFit::Contain)
                                .w(px(288.))
                                .h(px(162.)),
                        ),
                )
                .child(note(format!("Embedded BMP · {thumbnail_bytes} bytes")))
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(rgb(FAINT))
                .child("No embedded thumbnail")
                .into_any_element(),
        };

        let open_path = path.clone();
        div()
            .id("project-viewer-backdrop")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xe8))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.project_viewer = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("project-viewer-card")
                    .w(px(700.))
                    .max_h(px(800.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_2xl()
                    .bg(glass(0xf7))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::Info.el(15.).text_color(rgb(ACCENT)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_lg()
                                            .text_color(rgb(TEXT))
                                            .child("Project viewer"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .truncate()
                                            .child(SharedString::from(path_label)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("viewer-close-x")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(ghost_hover()))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Close.el(12.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.project_viewer = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("viewer-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(thumbnail_el)
                            .child(section("PROJECT"))
                            .child(meta_row("Name", name))
                            .child(meta_row("Format", format_label.to_string()))
                            .child(meta_row("Version", version.to_string()))
                            .child(meta_row(
                                "Resolution",
                                format!(
                                    "{}×{} (output {output_w}×{output_h})",
                                    project.width, project.height
                                ),
                            ))
                            .child(meta_row("Frame rate", format!("{fps} fps")))
                            .child(meta_row("Sample rate", format!("{sample_rate} Hz")))
                            .child(meta_row(
                                "Background",
                                format!(
                                    "#{:02X}{:02X}{:02X} · alpha {alpha}",
                                    background[0], background[1], background[2]
                                ),
                            ))
                            .child(meta_row(
                                "Cull",
                                if cull { "on" } else { "off" }.to_string(),
                            ))
                            .child(meta_row(
                                "Crop",
                                format!("{crop_x},{crop_y},{crop_w},{crop_h}"),
                            ))
                            .child(meta_row("Duration", duration))
                            .child(meta_row(
                                "Tracks",
                                format!(
                                    "{track_count} ({video_tracks} video · {audio_tracks} audio)"
                                ),
                            ))
                            .child(meta_row("Clips", clip_count.to_string()))
                            .child(meta_row("Media files", media_count.to_string()))
                            .child(meta_row("Blur keys", blur_keys.to_string()))
                            .child(section("TRACKS"))
                            .children(track_rows),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child("Read-only view"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("viewer-open-editor")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(rgb(ACCENT))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(INK))
                                    .hover(|style| style.bg(rgb(ACCENT_HI)))
                                    .child(Icon::Folder.el(12.).text_color(rgb(INK)))
                                    .child("Open in editor")
                                    .on_click(cx.listener(
                                        move |this, _: &gpui::ClickEvent, _, cx| {
                                            let path = open_path.clone();
                                            this.project_viewer = None;
                                            this.open_project(path, cx);
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .id("viewer-close")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child("Close")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.project_viewer = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Human-readable project properties tool: every field that defines the
    /// composition, with inline editing and direct `.qdit` export.
    fn project_props_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let name = self.project.name.clone();
        let width = self.project.width;
        let height = self.project.height;
        let fps = fps_text(self.project.fps);
        let sample_rate = self.project.sample_rate;
        let alpha = self.project.background_alpha;
        let background = self.project.background;
        let (crop_x, crop_y, crop_w, crop_h) = self.project.crop_pixels();
        let (output_w, output_h) = self.project.output_size();
        let duration = short_duration(self.project.duration());
        let track_count = self.project.tracks.len();
        let video_tracks = self
            .project
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .count();
        let audio_tracks = track_count.saturating_sub(video_tracks);
        let clip_count: usize = self
            .project
            .tracks
            .iter()
            .map(|track| track.clips.len())
            .sum();
        let media_count = self.project.media_paths().len();
        let blur_keys = self.project.blur_keys.len();
        let cull = self.project.cull_offscreen;
        let crop_reset = !self.project.crop.is_full();
        let path_label = self
            .project_path
            .as_deref()
            .map(friendly_path)
            .unwrap_or_else(|| "Unsaved project".to_string());
        let format_label = self
            .project_path
            .as_ref()
            .and_then(|path| path.extension())
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                if ext.eq_ignore_ascii_case("json") {
                    "Legacy JSON"
                } else {
                    "Binary .qdit"
                }
            })
            .unwrap_or("Not saved yet");

        let label = |text: &'static str| {
            div()
                .w(px(116.))
                .flex_none()
                .text_xs()
                .text_color(rgb(MUTED))
                .child(text)
        };
        let note = |text: String| {
            div()
                .text_xs()
                .text_color(rgb(FAINT))
                .child(SharedString::from(text))
        };
        let meta_row = |name: &'static str, value: String| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(label(name))
                .child(note(value))
        };
        let section =
            |text: &'static str| div().pt_2().text_xs().text_color(rgb(FAINT)).child(text);

        let name_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Name"))
            .child(div().flex_1().child(self.prop_edit_button(
                cx,
                ProjectProp::Name,
                name,
                ("prop-name", 0),
            )));

        let resolution_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Resolution"))
            .child(self.prop_edit_button(
                cx,
                ProjectProp::Width,
                width.to_string(),
                ("prop-width", 1),
            ))
            .child(note("×".to_string()))
            .child(self.prop_edit_button(
                cx,
                ProjectProp::Height,
                height.to_string(),
                ("prop-height", 2),
            ))
            .child(note(format!("pixels · output {output_w}×{output_h}")));

        let timing_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Timing"))
            .child(self.prop_edit_button(cx, ProjectProp::Fps, fps, ("prop-fps", 3)))
            .child(note("fps".to_string()))
            .child(self.prop_edit_button(
                cx,
                ProjectProp::SampleRate,
                sample_rate.to_string(),
                ("prop-rate", 4),
            ))
            .child(note("Hz".to_string()));

        let background_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Background"))
            .child(
                div()
                    .id("props-bg-colour")
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded_md()
                    .bg(ghost())
                    .border_1()
                    .border_color(line_soft())
                    .cursor_pointer()
                    .hover(|style| style.bg(ghost_hover()))
                    .child(
                        div()
                            .w(px(12.))
                            .h(px(12.))
                            .rounded_sm()
                            .bg(rgba(
                                (background[0] as u32) << 24
                                    | (background[1] as u32) << 16
                                    | (background[2] as u32) << 8
                                    | alpha as u32,
                            ))
                            .border_1()
                            .border_color(rgba(0xffffff33)),
                    )
                    .child(note(format!(
                        "#{:02X}{:02X}{:02X}",
                        background[0], background[1], background[2]
                    )))
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.open_color_picker(ColorTarget::Background, cx);
                    })),
            )
            .child(self.prop_edit_button(
                cx,
                ProjectProp::BackgroundAlpha,
                alpha.to_string(),
                ("prop-alpha", 5),
            ))
            .child(note("alpha 0–255".to_string()));

        let crop_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Crop"))
            .child(self.prop_edit_button(
                cx,
                ProjectProp::Crop,
                format!("{crop_x},{crop_y},{crop_w},{crop_h}"),
                ("prop-crop", 6),
            ))
            .child(note("X,Y,WIDTH,HEIGHT".to_string()))
            .when(crop_reset, |el| {
                el.child(
                    div()
                        .id("props-crop-reset")
                        .h(px(24.))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(ghost())
                        .cursor_pointer()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .hover(|style| style.bg(ghost_hover()))
                        .child("Reset")
                        .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            this.reset_project_crop(cx);
                        })),
                )
            });

        let cull_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label("Off-screen layers"))
            .child(
                div()
                    .id("props-cull")
                    .h(px(26.))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded_full()
                    .bg(if cull { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(if cull { accent_line() } else { line_soft() })
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if cull { rgb(ACCENT) } else { rgb(MUTED) })
                    .child(if cull { "Culled" } else { "Rendered" })
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        this.project.cull_offscreen = !this.project.cull_offscreen;
                        this.mark_dirty(cx, false);
                        this.request_preview(false);
                    })),
            )
            .child(note("skip decoding layers outside the camera".to_string()));

        let summary = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section("TIMELINE"))
            .child(meta_row("Duration", duration))
            .child(meta_row(
                "Tracks",
                format!("{track_count} ({video_tracks} video · {audio_tracks} audio)"),
            ))
            .child(meta_row("Clips", clip_count.to_string()))
            .child(meta_row("Media files", media_count.to_string()))
            .child(meta_row("Blur keys", blur_keys.to_string()));

        let file_rows = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section("FILE"))
            .child(meta_row("Format", format_label.to_string()))
            .child(meta_row("Path", path_label))
            .child(meta_row(
                "Thumbnail",
                format!(
                    "BMP {}×{} of the first frame, embedded in .qdit saves",
                    PROJECT_THUMB_W, PROJECT_THUMB_H
                ),
            ));

        div()
            .id("project-props-backdrop")
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xe8))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_project_props(cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("project-props-card")
                    .w(px(620.))
                    .max_h(px(760.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_2xl()
                    .bg(glass(0xf7))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::Settings.el(15.).text_color(rgb(ACCENT)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_lg()
                                            .text_color(rgb(TEXT))
                                            .child("Project properties"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .child(
                                                "Human-readable fields · edits apply live · Enter to commit",
                                            ),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("props-close-x")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(ghost_hover()))
                                    .text_color(rgb(MUTED))
                                    .child(Icon::Close.el(12.))
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.close_project_props(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("props-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(section("PROJECT"))
                            .child(name_row)
                            .child(resolution_row)
                            .child(timing_row)
                            .child(background_row)
                            .child(crop_row)
                            .child(cull_row)
                            .child(summary)
                            .child(file_rows),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child("Edits are undoable and saved with the project"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("props-save")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child(Icon::Save.el(12.).text_color(rgb(MUTED)))
                                    .child("Save")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        if this.props_edit.is_some() {
                                            this.commit_prop_edit(cx);
                                        }
                                        if let Some(path) = this.project_path.clone() {
                                            this.save_project_to(path);
                                        } else {
                                            this.dialog_save_project();
                                        }
                                        this.show_props = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("props-save-qdit")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(rgb(ACCENT))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(INK))
                                    .hover(|style| style.bg(rgb(ACCENT_HI)))
                                    .child(Icon::Save.el(12.).text_color(rgb(INK)))
                                    .child("Save as .qdit…")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        if this.props_edit.is_some() {
                                            this.commit_prop_edit(cx);
                                        }
                                        this.show_props = false;
                                        this.dialog_save_project_qdit();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("props-close")
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .hover(|style| style.bg(ghost_hover()))
                                    .child("Close")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.close_project_props(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn settings_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        const PRESETS: &[(&str, u32, u32)] = &[
            ("4K UHD", 3840, 2160),
            ("DCI 4K", 4096, 2160),
            ("1440p", 2560, 1440),
            ("1080p", 1920, 1080),
            ("720p", 1280, 720),
            ("480p", 854, 480),
            ("1080p vertical", 1080, 1920),
            ("Square 1080", 1080, 1080),
            ("720p vertical", 720, 1280),
            ("4:3 1440", 1440, 1080),
        ];
        let mut preset_buttons = Vec::new();
        for (index, (label, width, height)) in PRESETS.iter().enumerate() {
            let selected = self.project.width == *width && self.project.height == *height;
            preset_buttons.push(
                div()
                    .id(("preset", index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(SharedString::from(*label))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.set_project_resolution(*width, *height, cx);
                    }))
                    .into_any_element(),
            );
        }

        let cull_active = self.project.cull_offscreen;
        let size_editing = self.settings_size_edit.is_some();
        let size_label = if let Some(text) = &self.settings_size_edit {
            format!("{text}▏")
        } else {
            format!("{}×{}", self.project.width, self.project.height)
        };
        let (crop_x, crop_y, crop_w, crop_h) = self.project.crop_pixels();
        let crop_editing = self.settings_crop_edit.is_some();
        let crop_label = if let Some(text) = &self.settings_crop_edit {
            format!("{text}▏")
        } else if self.project.crop.is_full() {
            "Full frame".to_string()
        } else {
            format!("{crop_x},{crop_y},{crop_w},{crop_h}")
        };
        let (output_w, output_h) = self.project.output_size();
        let asset_dropdown_open = self.settings_asset_dropdown;
        let fps_editing = self.fps_edit.is_some();
        let fps_label = if let Some(text) = &self.fps_edit {
            format!("{text}▏")
        } else {
            fps_text(self.project.fps)
        };

        div()
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xe8))
            .child(
                div()
                    .w(px(520.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_md()
                    .bg(glass_strong(0xF2))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .text_lg()
                                    .text_color(rgb(TEXT))
                                    .child("Project settings"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("close-settings")
                                    .px_2()
                                    .cursor_pointer()
                                    .text_color(rgb(MUTED))
                                    .child("✕")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        if this.settings_size_edit.is_some() {
                                            this.commit_size_edit(cx);
                                        }
                                        if this.settings_crop_edit.is_some() {
                                            this.commit_crop_edit(cx);
                                        }
                                        this.settings_asset_dropdown = false;
                                        this.show_settings = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Common resolutions"),
                    )
                    .child(div().flex().flex_wrap().gap_1().children(preset_buttons))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Custom"))
                            .child(
                                div()
                                    .id("custom-resolution")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if size_editing { accent_soft() } else { ghost() })
                                    .border_1()
                                    .border_color(if size_editing {
                                        accent_line()
                                    } else {
                                        ghost()
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(size_label)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                            if this.settings_size_edit.is_some() {
                                                this.commit_size_edit(cx);
                                            } else {
                                                this.begin_size_edit(cx);
                                            }
                                            cx.stop_propagation();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("type WIDTHxHEIGHT, Enter to apply"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Crop"))
                            .child(
                                div()
                                    .id("custom-crop")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if crop_editing { accent_soft() } else { ghost() })
                                    .border_1()
                                    .border_color(if crop_editing {
                                        accent_line()
                                    } else {
                                        ghost()
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(crop_label)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                            if this.settings_crop_edit.is_some() {
                                                this.commit_crop_edit(cx);
                                            } else {
                                                this.begin_crop_edit(cx);
                                            }
                                            cx.stop_propagation();
                                        }),
                                    ),
                            )
                            .when(!self.project.crop.is_full(), |el| {
                                el.child(
                                    div()
                                        .id("reset-crop")
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .bg(ghost())
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(rgb(MUTED))
                                        .hover(|style| style.bg(ghost_hover()))
                                        .child("Reset")
                                        .on_click(cx.listener(
                                            |this, _: &gpui::ClickEvent, _, cx| {
                                                this.reset_project_crop(cx);
                                            },
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("X,Y,WIDTH,HEIGHT · Enter to apply"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child(format!("Output {output_w}×{output_h}")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("From asset"))
                            .child({
                                let anchor = self.settings_asset_anchor.clone();
                                div()
                                    .id("settings-asset-trigger")
                                    .w(px(250.))
                                    .px_2()
                                    .py_1()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .rounded_md()
                                    .bg(if asset_dropdown_open {
                                        accent_soft()
                                    } else {
                                        ghost()
                                    })
                                    .border_1()
                                    .border_color(if asset_dropdown_open {
                                        accent_line()
                                    } else {
                                        ghost()
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(Icon::Movie.el(12.).text_color(rgb(ACCENT)))
                                    .child("Choose asset…")
                                    .child(div().flex_1())
                                    .child(Icon::ChevronDown.el(11.).text_color(rgb(MUTED)))
                                    .child(
                                        canvas(
                                            |_, _, _| {},
                                            move |bounds, _, _, _| {
                                                *anchor.borrow_mut() = Some(bounds);
                                            },
                                        )
                                        .absolute()
                                        .left_0()
                                        .top_0()
                                        .size_full(),
                                    )
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.settings_asset_dropdown =
                                            !this.settings_asset_dropdown;
                                        cx.notify();
                                    }))
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("thumbnail · file name · type"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(MUTED)).child("Frame rate"))
                            .child(
                                div()
                                    .id("settings-fps")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if fps_editing { accent_soft() } else { ghost() })
                                    .border_1()
                                    .border_color(if fps_editing { accent_line() } else { ghost() })
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child(fps_label)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                            if this.fps_edit.is_some() {
                                                this.commit_fps_edit(cx);
                                            } else {
                                                this.begin_fps_edit(cx);
                                            }
                                            cx.stop_propagation();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("any value >= 1"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("Off-screen layers"),
                            )
                            .child(
                                div()
                                    .id("cull-toggle")
                                    .px_3()
                                    .py_1()
                                    .rounded_full()
                                    .bg(if cull_active { accent_soft() } else { ghost() })
                                    .border_1()
                                    .border_color(if cull_active {
                                        accent_line()
                                    } else {
                                        line_soft()
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(if cull_active { rgb(ACCENT) } else { rgb(MUTED) })
                                    .child(if cull_active { "Culled" } else { "Rendered" })
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.project.cull_offscreen = !this.project.cull_offscreen;
                                        this.mark_dirty(cx, false);
                                        this.request_preview(false);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FAINT))
                                    .child("skip decoding layers outside the camera"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child("Presets apply immediately · Esc closes"),
                    ),
            )
            .into_any_element()
    }

    fn export_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let container = self.export_ui.container;

        let mut format_buttons = Vec::new();
        for (fmt_index, c) in Container::ALL.iter().enumerate() {
            let selected = *c == container;
            format_buttons.push(
                div()
                    .id(("fmt", fmt_index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(SharedString::from(c.extension().to_uppercase()))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.export_ui.set_container(*c);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let mut codec_buttons = Vec::new();
        for (codec_index, codec) in container.video_codecs().iter().enumerate() {
            let selected = *codec == self.export_ui.video;
            codec_buttons.push(
                div()
                    .id(("codec", codec_index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(SharedString::from(codec.label()))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.export_ui.video = *codec;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let mut quality_buttons = Vec::new();
        for q in [
            QualityChoice::Low,
            QualityChoice::Medium,
            QualityChoice::High,
            QualityChoice::Ultra,
        ] {
            let selected = q == self.export_ui.quality;
            quality_buttons.push(
                div()
                    .id(("quality", q as usize))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(q.label())
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.export_ui.quality = q;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let mut scale_buttons = Vec::new();
        for (index, filter) in ScaleFilter::ALL.iter().enumerate() {
            let selected = *filter == self.export_ui.scale;
            scale_buttons.push(
                div()
                    .id(("scale", index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(SharedString::from(filter.label()))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.export_ui.scale = *filter;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let mut resolution_buttons = Vec::new();
        for (res_index, r) in [
            ResolutionChoice::Project,
            ResolutionChoice::Uhd,
            ResolutionChoice::FullHd,
            ResolutionChoice::Hd,
        ]
        .into_iter()
        .enumerate()
        {
            let selected = r == self.export_ui.resolution;
            resolution_buttons.push(
                div()
                    .id(("res", res_index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if selected { accent_soft() } else { ghost() })
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { LINE }))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(if selected { ACCENT } else { TEXT }))
                    .child(r.label())
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                        this.export_ui.resolution = r;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let hw_selected = self.export_ui.prefer_hardware;
        let hw_toggle = div()
            .id("hw-toggle")
            .px_2()
            .py_1()
            .rounded_md()
            .bg(if hw_selected { accent_soft() } else { ghost() })
            .border_1()
            .border_color(rgb(if hw_selected { ACCENT } else { LINE }))
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(if hw_selected { ACCENT } else { TEXT }))
            .child(if hw_selected {
                "Hardware: auto"
            } else {
                "Hardware: off"
            })
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.export_ui.prefer_hardware = !this.export_ui.prefer_hardware;
                cx.notify();
            }));

        let audio_toggle = div()
            .id("audio-toggle")
            .px_2()
            .py_1()
            .rounded_md()
            .bg(if self.export_ui.include_audio {
                accent_soft()
            } else {
                ghost()
            })
            .border_1()
            .border_color(rgb(if self.export_ui.include_audio {
                ACCENT
            } else {
                LINE
            }))
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(if self.export_ui.include_audio {
                ACCENT
            } else {
                TEXT
            }))
            .child(if self.export_ui.include_audio {
                "Audio: included"
            } else {
                "Audio: muted"
            })
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.export_ui.include_audio = !this.export_ui.include_audio;
                cx.notify();
            }));

        let progress_section = if let Some(run) = &self.export_run {
            let fraction = run.progress.as_ref().map(|p| p.fraction).unwrap_or(0.0);
            let phase = run
                .progress
                .as_ref()
                .map(|p| {
                    let eta = p
                        .eta_secs
                        .map(|e| format!(" · ETA {:.0}s", e))
                        .unwrap_or_default();
                    format!("{} · {:.1} fps{}", p.phase, p.fps, eta)
                })
                .unwrap_or_else(|| "Starting".to_string());
            let done = run.done.clone();
            let failed = run.failed.clone();
            let log = run.log.clone();
            let preview = run.preview.clone();
            let output = run.output.clone();
            let preview_el = match preview {
                Some(image) => div()
                    .w_full()
                    .h(px(150.))
                    .rounded_md()
                    .bg(rgb(BG_STAGE))
                    .overflow_hidden()
                    .child(
                        img(ImageSource::Render(image))
                            .object_fit(ObjectFit::Contain)
                            .size_full(),
                    )
                    .into_any_element(),
                None => div()
                    .w_full()
                    .h(px(150.))
                    .rounded_md()
                    .bg(rgb(BG_STAGE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Waiting for the first exported frame…"),
                    )
                    .into_any_element(),
            };
            let open_location = output.map(|path| {
                div()
                    .id("open-location")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(ghost())
                    .border_1()
                    .border_color(line())
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child("Open export location")
                    .on_click(move |_, _, _| {
                        crate::platform::reveal_in_file_manager(&path);
                    })
            });
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(preview_el)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .relative()
                                .w(px(300.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(ghost())
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .bg(rgb(ACCENT))
                                        .w(px(300.0 * fraction.clamp(0.0, 1.0))),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child(format!("{:.0}%", fraction * 100.0)),
                        ),
                )
                .child(div().text_xs().text_color(rgb(MUTED)).child(phase))
                .child(div().text_xs().text_color(rgb(FAINT)).child(log))
                .when_some(done, |el, message| {
                    el.child(div().text_xs().text_color(rgb(ACCENT)).child(message))
                })
                .when_some(failed, |el, message| {
                    el.child(div().text_xs().text_color(rgb(DANGER)).child(message))
                })
                .when_some(open_location, |el, button| el.child(button))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let export_button = div()
            .id("do-export")
            .px_4()
            .py_1()
            .rounded_md()
            .bg(rgb(ACCENT))
            .border_1()
            .border_color(accent_line())
            .cursor_pointer()
            .text_sm()
            .text_color(rgb(INK))
            .child("Export…")
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.dialog_export();
                cx.notify();
            }));

        let export_finished = self
            .export_run
            .as_ref()
            .map(|run| run.done.is_some() || run.failed.is_some())
            .unwrap_or(false);
        let cancel_button = if export_finished {
            div()
                .id("close-export-done")
                .h(px(32.))
                .px_4()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded_full()
                .bg(accent_soft())
                .border_1()
                .border_color(accent_line())
                .cursor_pointer()
                .text_sm()
                .text_color(rgb(ACCENT))
                .hover(|style| style.bg(ghost_hover()))
                .child(Icon::Check.el(13.).text_color(rgb(ACCENT)))
                .child("Close")
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    this.export_run = None;
                    this.show_export = false;
                    cx.notify();
                }))
        } else {
            div()
                .id("cancel-export")
                .h(px(32.))
                .px_4()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded_full()
                .bg(with_alpha(DANGER, 0x22))
                .border_1()
                .border_color(with_alpha(DANGER, 0x55))
                .cursor_pointer()
                .text_sm()
                .text_color(rgb(DANGER))
                .hover(|style| style.bg(with_alpha(DANGER, 0x28)))
                .child(Icon::Close.el(13.).text_color(rgb(DANGER)))
                .child("Cancel")
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(run) = &this.export_run {
                        run.cancel.store(true, Ordering::Relaxed);
                    }
                    cx.notify();
                }))
        };

        div()
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(BG, 0xe8))
            .child(
                div()
                    .w(px(520.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_md()
                    .bg(glass_strong(0xF2))
                    .border_1()
                    .border_color(line())
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().text_lg().text_color(rgb(TEXT)).child("Export"))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("close-export")
                                    .px_2()
                                    .cursor_pointer()
                                    .text_color(rgb(MUTED))
                                    .child("✕")
                                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                        this.show_export = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(MUTED)).child("Format"))
                    .child(div().flex().flex_wrap().gap_1().children(format_buttons))
                    .child(div().text_xs().text_color(rgb(MUTED)).child("Video codec"))
                    .child(div().flex().flex_wrap().gap_1().children(codec_buttons))
                    .child(div().text_xs().text_color(rgb(MUTED)).child("Quality"))
                    .child(div().flex().flex_wrap().gap_1().children(quality_buttons))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Scaling (upscale / downscale)"),
                    )
                    .child(div().flex().flex_wrap().gap_1().children(scale_buttons))
                    .child(div().text_xs().text_color(rgb(MUTED)).child("Resolution"))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(resolution_buttons),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(hw_toggle)
                            .child(audio_toggle),
                    )
                    .child({
                        let (bytes, bps) = self.export_ui.projected_size(&self.project);
                        let duration = self.project.duration();
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(rgb(BG_STAGE))
                            .border_1()
                            .border_color(line_soft())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .child("Projected output size"),
                                    )
                                    .child(div().text_xs().text_color(rgb(FAINT)).child(format!(
                                        "{} · {:.1} Mbps · {} frames",
                                        short_duration(duration),
                                        bps / 1_000_000.0,
                                        (duration * self.project.fps as f64).round() as u64
                                    ))),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(ACCENT))
                                    .child(format!("≈ {}", format_bytes(bytes))),
                            )
                    })
                    .child(progress_section)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(export_button)
                            .child(div().flex_1())
                            .child(cancel_button),
                    ),
            )
            .into_any_element()
    }
}

struct MirrorPanel {
    editor: Entity<Editor>,
    panel: DetachedPanel,
    _observer: gpui::Subscription,
    _ticker: Task<()>,
}

impl MirrorPanel {
    fn new(editor: Entity<Editor>, panel: DetachedPanel, cx: &mut Context<Self>) -> Self {
        let observer = cx.observe(&editor, |_, _, cx| cx.notify());
        let ticker = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                let alive = weak
                    .update(cx, |_, cx| {
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });
        Self {
            editor,
            panel,
            _observer: observer,
            _ticker: ticker,
        }
    }
}

impl Render for MirrorPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = self.editor.read(cx);
        let weak = self.editor.downgrade();
        let rejoin = {
            let weak = weak.clone();
            div()
                .id("mirror-rejoin")
                .h(px(24.))
                .px_3()
                .flex()
                .items_center()
                .gap_1()
                .rounded_full()
                .bg(accent_soft())
                .border_1()
                .border_color(accent_line())
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(ACCENT))
                .hover(|style| style.bg(with_alpha(ACCENT, 0x30)))
                .child(Icon::PanelLeft.el(12.))
                .child("Rejoin")
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    let _ = weak.update(cx, |editor, cx| {
                        editor.detached_window = None;
                        editor.detached_panel = None;
                        editor.show_preview = true;
                        editor.show_timeline = true;
                        editor.status = "Panels rejoined".to_string();
                        cx.notify();
                    });
                    window.remove_window();
                })
        };

        let panel_icon = match self.panel {
            DetachedPanel::Preview => Icon::Movie,
            DetachedPanel::Timeline => Icon::Stack,
        };
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(34.))
            .w_full()
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(line_soft())
            .child(panel_icon.el(13.).text_color(rgb(ACCENT)))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(self.panel.title())),
            )
            .child(div().flex_1())
            .child(rejoin);

        match self.panel {
            DetachedPanel::Preview => {
                let time = model::timecode(editor.playhead, editor.project.fps);
                let duration = model::timecode(editor.project.duration(), editor.project.fps);
                let play_icon = if editor.playing {
                    Icon::Pause
                } else {
                    Icon::Play
                };
                let weak_play = weak.clone();
                let preview = editor.preview.clone();
                let mut stage = div()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgb(BG_STAGE));
                if let Some(image) = preview {
                    stage = stage.child(
                        img(ImageSource::Render(image))
                            .object_fit(ObjectFit::Contain)
                            .w_full()
                            .h_full(),
                    );
                } else {
                    stage = stage.child(div().text_xs().text_color(rgb(MUTED)).child("No frame"));
                }
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .bg(rgb(BG))
                    .text_color(rgb(TEXT))
                    .child(header)
                    .child(stage)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .h(px(TRANSPORT_H))
                            .bg(rgb(PANEL))
                            .border_t_1()
                            .border_color(line_soft())
                            .child(
                                div()
                                    .id("mirror-play")
                                    .w(px(30.))
                                    .h(px(30.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(rgb(ACCENT))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(ACCENT_HI)))
                                    .child(play_icon.el(15.).text_color(rgb(INK)))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        let _ = weak_play.update(cx, |editor, cx| {
                                            editor.toggle_play(cx);
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .child(format!("{time} / {duration}")),
                            )
                            .child(div().flex_1())
                            .child(div().text_xs().text_color(rgb(MUTED)).child({
                                let (width, height) = editor.project.output_size();
                                format!("{width}×{height} · {:.2} fps", editor.project.fps)
                            })),
                    )
                    .into_any_element()
            }
            DetachedPanel::Timeline => {
                let duration = editor.project.duration();
                let pps = 90.0f32;
                let playhead = editor.playhead as f32;
                let mut ticks: Vec<AnyElement> = Vec::new();
                let mut t = 0.0f64;
                while t <= duration + 1.0 {
                    let x = (t as f32) * pps;
                    ticks.push(
                        div()
                            .absolute()
                            .left(px(x))
                            .top_0()
                            .w(px(1.))
                            .h(px(10.))
                            .bg(rgb(LINE))
                            .into_any_element(),
                    );
                    if (t / 4.0).fract().abs() < 0.01 {
                        ticks.push(
                            div()
                                .absolute()
                                .left(px(x + 3.0))
                                .top(px(0.))
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child(SharedString::from(model::short_duration(t)))
                                .into_any_element(),
                        );
                    }
                    t += 1.0;
                }
                let mut rows: Vec<AnyElement> = Vec::new();
                for track in &editor.project.tracks {
                    let is_audio = track.kind == TrackKind::Audio;
                    let mut lane = div()
                        .relative()
                        .flex_1()
                        .h(px(56.))
                        .bg(rgb(PANEL))
                        .border_b_1()
                        .border_color(line_soft());
                    for clip in &track.clips {
                        let left = clip.start as f32 * pps;
                        let width = (clip.duration as f32 * pps).max(8.0);
                        lane = lane.child(
                            div()
                                .absolute()
                                .left(px(left))
                                .top(px(6.))
                                .w(px(width))
                                .h(px(44.))
                                .rounded_lg()
                                .bg(rgb(if is_audio { WAVE_BG } else { VIDEO_CLIP }))
                                .border_1()
                                .border_color(line_soft())
                                .overflow_hidden()
                                .child(
                                    div()
                                        .px_2()
                                        .text_xs()
                                        .text_color(rgb(if is_audio { GREEN } else { CYAN }))
                                        .child(SharedString::from(clip.name.clone())),
                                ),
                        );
                    }
                    rows.push(
                        div()
                            .flex()
                            .child(
                                div()
                                    .w(px(132.))
                                    .h(px(56.))
                                    .px_2()
                                    .flex()
                                    .flex_col()
                                    .justify_center()
                                    .bg(rgb(PANEL))
                                    .border_b_1()
                                    .border_color(line_soft())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(if is_audio { GREEN } else { TEXT }))
                                            .child(SharedString::from(track.name.clone())),
                                    )
                                    .child(
                                        div().text_xs().text_color(rgb(MUTED)).child(if is_audio {
                                            "audio"
                                        } else {
                                            "video"
                                        }),
                                    ),
                            )
                            .child(lane)
                            .into_any_element(),
                    );
                }
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .bg(rgb(BG))
                    .text_color(rgb(TEXT))
                    .child(header)
                    .child(
                        div()
                            .relative()
                            .flex()
                            .h(px(28.))
                            .child(
                                div()
                                    .w(px(132.))
                                    .h(px(28.))
                                    .bg(rgb(PANEL_2))
                                    .border_b_1()
                                    .border_color(line_soft()),
                            )
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .bg(rgb(PANEL_2))
                                    .border_b_1()
                                    .border_color(line_soft())
                                    .children(ticks),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_hidden()
                            .children(rows)
                            .child(
                                div()
                                    .absolute()
                                    .left(px(132.0 + playhead * pps))
                                    .top_0()
                                    .bottom_0()
                                    .w(px(1.))
                                    .bg(rgb(ACCENT)),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

struct AboutView {
    logo: Option<Arc<RenderImage>>,
    mascot: Option<Arc<RenderImage>>,
}

impl AboutView {
    fn new() -> Self {
        Self {
            logo: decode_icon(),
            mascot: decode_image(MASCOT_ART),
        }
    }
}

impl Render for AboutView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut art = div()
            .relative()
            .w(px(96.))
            .h(px(96.))
            .flex_none()
            .rounded_2xl()
            .overflow_hidden()
            .bg(rgb(PANEL_2))
            .border_1()
            .border_color(line());
        if let Some(logo) = self.logo.clone() {
            art = art.child(
                img(ImageSource::Render(logo))
                    .object_fit(ObjectFit::Cover)
                    .size_full(),
            );
        }
        let mut mascot_art = div().w(px(156.)).h(px(156.)).flex_none();
        if let Some(mascot) = self.mascot.clone() {
            mascot_art = mascot_art.child(
                img(ImageSource::Render(mascot))
                    .object_fit(ObjectFit::Contain)
                    .size_full(),
            );
        }
        let features = [
            (Icon::Movie, "Multi-track timeline"),
            (Icon::Cpu, "GPU decode & encode"),
            (Icon::Keyframe, "Live keyframes"),
            (Icon::Export, "MP4 · MOV · MKV · WebM"),
        ];
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(art)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_2xl().text_color(rgb(TEXT)).child("Qdit"))
                                    .child(
                                        div()
                                            .px_2()
                                            .py(px(1.))
                                            .rounded_full()
                                            .bg(accent_soft())
                                            .text_xs()
                                            .text_color(rgb(ACCENT))
                                            .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                                    ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(MUTED))
                                    .child("A focused, hardware-accelerated video editor."),
                            ),
                    )
                    .child(div().flex_1())
                    .child(mascot_art),
            )
            .child(
                div()
                    .rounded_xl()
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(line_soft())
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(FAINT)).child("BUILT WITH"))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1p5()
                            .children(features.iter().map(|(icon, feature)| {
                                div()
                                    .px_3()
                                    .py_1()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_full()
                                    .bg(ghost())
                                    .border_1()
                                    .border_color(line_soft())
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .child(icon.el(12.).text_color(rgb(ACCENT)))
                                    .child(SharedString::from(*feature))
                                    .into_any_element()
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::Info.el(12.).text_color(rgb(FAINT)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child("Rust · GPUI · FFmpeg · wgpu-free metal-style compositing"),
                    ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .child("Made for people who cut fast."),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("about-close")
                            .h(px(30.))
                            .px_4()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_full()
                            .bg(rgb(ACCENT))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(INK))
                            .hover(|style| style.bg(rgb(ACCENT_HI)))
                            .child(Icon::Check.el(13.).text_color(rgb(INK)))
                            .child("Close")
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_window_id = Some(window.window_handle().window_id());
        let titlebar = self.titlebar(window, cx);
        if self.splash {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(BG))
                .text_color(rgb(TEXT))
                .child(titlebar)
                .child(div().flex_1().min_h(px(0.)).child(self.splash_view()))
                .into_any_element();
        }
        let mut root = div()
            .id("qdit-root")
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.context_menu = None;
                    this.open_menu = None;
                    this.open_submenu = None;
                    if this.blur_draw_mode {
                        let in_preview = this.preview_bounds.borrow().contains(&event.position);
                        if !in_preview {
                            this.blur_draw_mode = false;
                            this.status = "Blur drawing cancelled".to_string();
                        }
                    }
                    if this.fps_edit.is_some() {
                        this.commit_fps_edit(cx);
                    }
                    if this.settings_size_edit.is_some() {
                        this.commit_size_edit(cx);
                    }
                    if this.settings_crop_edit.is_some() {
                        this.commit_crop_edit(cx);
                    }
                    this.focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.on_mouse_move(event, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    if this.context_menu.is_some() {
                        this.context_menu = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.on_mouse_up(event, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.on_mouse_up(event, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.keybind_capture.is_some() {
                    if event.keystroke.key.eq_ignore_ascii_case("escape") {
                        this.keybind_capture = None;
                    } else if let Some(combo) = combo_from_keystroke(event) {
                        if let Some(index) = this.keybind_capture.take()
                            && let Some(entry) = this.keybinds.get_mut(index)
                        {
                            entry.1 = combo.clone();
                            let label = entry.0.label();
                            save_keybinds(&this.keybinds);
                            this.apply_keybinds(cx);
                            this.status = format!("{label}: {combo}");
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.show_keybinds && event.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.show_keybinds = false;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                this.handle_fps_key(event, cx);
            }))
            .on_drag_move::<ExternalPaths>(cx.listener(
                |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    let position = event.event.position;
                    let paths = event.drag(cx).paths();
                    let name = paths
                        .first()
                        .and_then(|path| path.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    // The asset only ever previews on a track that can hold it,
                    // so an audio file never suggests a video track (and the
                    // other way around).
                    let kind = paths
                        .first()
                        .map(|path| guess_media_kind(path))
                        .unwrap_or(MediaKind::Video);
                    let track = this.drop_track_at(position.y, kind);
                    let time = this.time_at(position.x).max(0.0);
                    let next = track.map(|track| DropPreview {
                        track,
                        time,
                        name,
                        kind,
                        x: f32_of(position.x),
                        y: f32_of(position.y),
                    });
                    let changed = match (&this.drop_preview, &next) {
                        (None, None) => false,
                        (Some(a), Some(b)) => {
                            a.track != b.track
                                || (a.time - b.time).abs() > 0.001
                                || a.name != b.name
                                || a.kind != b.kind
                        }
                        _ => true,
                    };
                    if changed {
                        this.drop_preview = next;
                        cx.notify();
                    }
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _: &FileDropEvent, _, cx| {
                if this.drop_preview.take().is_some() {
                    cx.notify();
                }
            }))
            .can_drop(|value, _, _| value.is::<ExternalPaths>())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let files: Vec<PathBuf> = paths
                    .paths()
                    .iter()
                    .filter(|path| path.is_file())
                    .cloned()
                    .collect();
                if files.is_empty() {
                    return;
                }
                if files.len() == 1
                    && files[0]
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .map(|ext| ext.eq_ignore_ascii_case("json"))
                        .unwrap_or(false)
                {
                    this.open_project(files[0].clone(), cx);
                    return;
                }
                let position = window.mouse_position();
                let kind = files
                    .first()
                    .map(|path| guess_media_kind(path))
                    .unwrap_or(MediaKind::Video);
                let time = this.time_at(position.x).max(0.0);
                // Honour the previewed track: it is already constrained to a
                // track kind that can hold this asset. Auto-scroll can leave
                // the pointer and the previewed time out of step, so prefer the
                // time the indicator was last drawn at.
                let preview = this.drop_preview.clone();
                let target = preview
                    .as_ref()
                    .filter(|drop| drop.kind == kind)
                    .and_then(|drop| {
                        this.project
                            .tracks
                            .get(drop.track)
                            .map(|track| (track.id, drop.time))
                    })
                    .or_else(|| {
                        this.drop_track_at(position.y, kind)
                            .and_then(|index| this.project.tracks.get(index))
                            .map(|track| (track.id, time))
                    });
                this.drop_preview = None;
                this.status = format!("Dropped {} file(s)", files.len());
                this.spawn_asset_load(files, true, target);
                cx.notify();
            }));
        if !self.text_editing()
            && !self.show_settings
            && !self.show_props
            && self.project_viewer.is_none()
            && !self.show_integration
            && !self.show_keybinds
            && !self.audio_locked()
        {
            root = root
                .on_action(cx.listener(|this, _: &PlayPause, _, cx| this.toggle_play(cx)))
                .on_action(cx.listener(|this, _: &SplitClip, _, cx| this.split(cx)))
                .on_action(cx.listener(|this, _: &DeleteClip, _, cx| this.delete_selected(cx)))
                .on_action(cx.listener(|this, _: &ImportMedia, _, _cx| this.dialog_import()))
                .on_action(cx.listener(|this, _: &ExportProject, _, _cx| this.dialog_export()))
                .on_action(cx.listener(|this, _: &SaveProject, _, _cx| this.dialog_save_project()))
                .on_action(cx.listener(|this, _: &OpenProject, _, _cx| this.dialog_open_project()))
                .on_action(cx.listener(|this, _: &NewProject, _, cx| this.new_project(cx)))
                .on_action(cx.listener(|this, _: &GoStart, _, cx| this.step(-1e9, cx)))
                .on_action(cx.listener(|this, _: &GoEnd, _, cx| this.step(1e9, cx)))
                .on_action(cx.listener(|this, _: &StepBack, _, cx| this.step(-1.0, cx)))
                .on_action(cx.listener(|this, _: &StepForward, _, cx| this.step(1.0, cx)))
                .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom(1.25, cx)))
                .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom(0.8, cx)))
                .on_action(cx.listener(|this, _: &ToggleFit, _, cx| this.cycle_fit(cx)))
                .on_action(cx.listener(|this, _: &Undo, _, cx| this.undo(cx)))
                .on_action(cx.listener(|this, _: &Redo, _, cx| this.redo(cx)))
                .on_action(cx.listener(|this, _: &CopyKeys, _, cx| this.copy_selected_keys(cx)))
                .on_action(cx.listener(|this, _: &PasteKeys, _, cx| this.paste_keys(cx)))
                .on_action(cx.listener(|this, _: &ToggleKeyTool, _, cx| {
                    this.key_tool = !this.key_tool;
                    if !this.key_tool {
                        this.selected_keys.clear();
                    }
                    this.status = if this.key_tool {
                        "Keyframe tool".to_string()
                    } else {
                        "Clip tool".to_string()
                    };
                    cx.notify();
                }));
        }
        let mut root = root;

        if self.show_preview {
            if self.detached_panel == Some(DetachedPanel::Preview) {
                root = root.child(self.detached_placeholder(DetachedPanel::Preview, cx));
            } else {
                root = root.child(self.preview_area(cx));
            }
        }
        if self.show_timeline {
            if self.show_preview {
                root = root.child(self.splitter(cx));
            } else {
                root = root.child(div().flex_1());
            }
            if self.detached_panel == Some(DetachedPanel::Timeline) {
                root = root.child(
                    div()
                        .h(px(self.timeline_height))
                        .w_full()
                        .child(self.detached_placeholder(DetachedPanel::Timeline, cx)),
                );
            } else {
                root = root.child(self.timeline_area(cx));
            }
        }
        if !self.show_preview && !self.show_timeline {
            root = root.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("All panels hidden — use View → Show Composition / Show Timeline"),
            );
        }
        root = root.child(self.status_bar(cx));
        root = root.child(self.cache_details_panel(cx));
        if self.open_menu.is_some() {
            root = root.child(self.menu_dropdown(cx));
        }
        if self.show_export {
            root = root.child(self.export_dialog(cx));
        }
        if self.show_settings {
            root = root.child(self.settings_dialog(cx));
        }
        if self.show_keybinds {
            root = root.child(self.keybinds_dialog(cx));
        }
        if self.show_props {
            root = root.child(self.project_props_dialog(cx));
        }
        if self.project_viewer.is_some() {
            root = root.child(self.project_viewer_dialog(cx));
        }
        if self.show_integration {
            root = root.child(self.integration_dialog(cx));
        }
        if self.message_box.is_some() {
            root = root.child(self.message_box_view(cx));
        }
        if self.color_picker.is_some() {
            root = root.child(self.color_picker_dialog(cx));
        }
        if self.color_eyedropper {
            let viewport = window.viewport_size();
            root = root.child(
                self.color_pick_cursor(f32::from(viewport.width), f32::from(viewport.height)),
            );
        }
        if !self.show_export
            && !self.show_settings
            && !self.show_props
            && self.context_menu.is_some()
        {
            root = root.child(self.context_menu_view(window, cx));
        }
        if !self.show_export
            && !self.show_settings
            && !self.show_props
            && self.project_viewer.is_none()
            && self.key_menu.is_some()
        {
            root = root.child(
                div()
                    .id("key-menu-backdrop")
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.key_menu = None;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            );
            root = root.child(self.key_menu_view(cx));
        }
        if self.inspector_dropdown.is_some()
            && !self.show_export
            && !self.show_settings
            && !self.show_props
        {
            root = root.child(
                div()
                    .id("inspector-dropdown-backdrop")
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.inspector_dropdown = None;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            );
            root = root.child(self.inspector_dropdown_view(cx));
        }
        if self.settings_asset_dropdown && self.show_settings && !self.show_export {
            root = root.child(
                div()
                    .id("settings-asset-backdrop")
                    .absolute()
                    .left_0()
                    .top_0()
                    .size_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.settings_asset_dropdown = false;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            );
            root = root.child(self.settings_asset_dropdown_view(cx));
        }
        if !self.pending_assets.is_empty() || self.resume_after_loading {
            root = root.child(self.asset_loading_popup());
        }
        if self.audio_locked() {
            root = root.child(self.audio_lock_overlay(cx));
        }
        if self.name_overlay.is_some() {
            root = root.child(self.asset_name_overlay());
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(titlebar)
            .child(root)
            .into_any_element()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.save_layout();
        if let Some(flag) = self.play_stop.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(mut child) = self.audio_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some((path, _)) = self.audio_cache.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Launch the GUI.
pub fn run(files: Vec<PathBuf>) {
    let _ = env_logger::try_init();
    #[cfg(target_os = "linux")]
    let icon = linux_window_icon();
    gpui_platform::application().run(move |cx| {
        #[allow(unused_mut)]
        let mut options = WindowOptions {
            // The editor always opens maximised; the bounds below are the
            // restore size used when the user un-maximises the window.
            window_bounds: Some(WindowBounds::Maximized(Bounds::centered(
                None,
                size(px(1360.), px(900.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("Qdit".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_min_size: Some(size(px(1040.), px(720.))),
            ..Default::default()
        };
        #[cfg(target_os = "linux")]
        {
            options.icon = icon.clone();
        }
        let files = files.clone();
        cx.open_window(options, move |window, cx| {
            let files = files.clone();
            let view = cx.new(move |cx| Editor::new(cx, files));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
            view
        })
        .expect("failed to open the Qdit window");
        cx.activate(true);
    });
}

#[cfg(target_os = "linux")]
fn linux_window_icon() -> Option<Arc<image::RgbaImage>> {
    let image = image::load_from_memory(ICON_ART).ok()?.to_rgba8();
    Some(Arc::new(image))
}

#[cfg(test)]
mod backdrop_tests {
    use super::{
        UiLayout, asset_detail_label, backdrop_blur, desaturate_bgra, format_bitrate,
        friendly_path, load_recent_thumb, path_has_audio_extension, reveal_scroll_target,
        store_recent_thumb_file,
    };

    #[test]
    fn bitrate_labels_read_like_a_spec_sheet() {
        assert_eq!(format_bitrate(0), "");
        assert_eq!(format_bitrate(320_000), "320 kb/s");
        assert_eq!(format_bitrate(1_500_000), "1.5 Mb/s");
        assert_eq!(format_bitrate(12_400_000), "12 Mb/s");
        assert_eq!(format_bitrate(85_000_000), "85 Mb/s");
    }

    #[test]
    fn asset_detail_label_reports_only_what_applies() {
        use std::path::Path;
        assert_eq!(
            asset_detail_label(Path::new("a/Big ClIp.MP4"), (1920, 1080), 8_400_000),
            "MP4 · 1920×1080 · 8.4 Mb/s"
        );
        // Audio has no frame, so only the container and rate are shown.
        assert_eq!(
            asset_detail_label(Path::new("music.wav"), (0, 0), 1_411_000),
            "WAV · 1.4 Mb/s"
        );
        // Stills carry no bitrate.
        assert_eq!(
            asset_detail_label(Path::new("still.png"), (1000, 800), 0),
            "PNG · 1000×800"
        );
        // Unknown size and rate leave just the container.
        assert_eq!(asset_detail_label(Path::new("clip.mkv"), (0, 0), 0), "MKV");
        assert_eq!(asset_detail_label(Path::new("no-extension"), (0, 0), 0), "");
    }

    #[test]
    fn jumping_to_the_ends_scrolls_only_when_needed() {
        // Already visible: the view must not move.
        assert_eq!(reveal_scroll_target(5.0, 0.0, 10.0), None);
        // At the very start it asks for scroll zero, which the caller (which
        // clamps to the scrollable range) treats as a no-op.
        assert_eq!(reveal_scroll_target(0.0, 0.0, 10.0), Some(0.0));
        // Jumped backwards off the left edge: land near the left edge.
        let target = reveal_scroll_target(18.0, 30.0, 10.0).expect("scrolls");
        assert!((target - 16.5).abs() < 0.01, "{target}");
        // Jumped past the right edge: bring the end into view without going negative.
        let target = reveal_scroll_target(120.0, 0.0, 10.0).expect("scrolls");
        assert!((target - 111.5).abs() < 0.01, "{target}");
        assert_eq!(reveal_scroll_target(1.0, 0.0, 0.0), None);
    }

    #[test]
    fn pending_frames_desaturate_without_touching_alpha() {
        let mut frame = vec![40u8, 180, 220, 200];
        desaturate_bgra(&mut frame);
        assert_eq!(frame[3], 200);
        // The strongly tinted pixel should move towards its luma value.
        assert!(frame[0] > 40);
        assert!(frame[2] < 220);
    }

    #[test]
    fn audio_extensions_are_detected() {
        assert!(path_has_audio_extension(std::path::Path::new("voice.WAV")));
        assert!(path_has_audio_extension(std::path::Path::new("track.mp3")));
        assert!(!path_has_audio_extension(std::path::Path::new("clip.mp4")));
        assert!(!path_has_audio_extension(std::path::Path::new("README")));
    }

    #[test]
    fn snapping_defaults_on_and_survives_layout_roundtrip() {
        assert!(UiLayout::default().snapping());
        assert!(UiLayout::default().gizmo_snapping());
        let layout = UiLayout {
            snap_enabled: Some(false),
            gizmo_snap: Some(false),
            ..UiLayout::default()
        };
        let json = serde_json::to_string(&layout).unwrap();
        let restored: UiLayout = serde_json::from_str(&json).unwrap();
        assert!(!restored.snapping());
        assert!(!restored.gizmo_snapping());
        let legacy: UiLayout = serde_json::from_str("{}").unwrap();
        assert!(legacy.snapping());
        assert!(legacy.gizmo_snapping());
    }

    #[test]
    fn recent_thumb_cache_roundtrips() {
        use std::path::Path;
        let dir = std::env::temp_dir().join("qdit-recent-thumb-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("thumb.bin");
        let pixels = std::sync::Arc::new(vec![120u8; 8 * 4 * 4]);
        let thumb = crate::media::ImageBuf {
            width: 8,
            height: 4,
            bgra: pixels,
        };
        assert!(store_recent_thumb_file(&file, &thumb));
        assert!(load_recent_thumb(&file).is_some());
        assert!(load_recent_thumb(Path::new("missing-recent-thumb.bin")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn friendly_paths_hide_windows_verbatim_prefix() {
        use std::path::Path;
        assert_eq!(
            friendly_path(Path::new(r"\\?\C:\Work\a.qdit.json")),
            r"C:\Work\a.qdit.json"
        );
        assert_eq!(
            friendly_path(Path::new(r"\\?\UNC\server\share\a.qdit.json")),
            r"\\server\share\a.qdit.json"
        );
        assert_eq!(friendly_path(Path::new("plain.json")), "plain.json");
    }

    #[test]
    fn blur_keeps_a_tiny_opaque_backdrop() {
        let (width, height) = (160u32, 90u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        for (index, pixel) in frame.chunks_exact_mut(4).enumerate() {
            let x = index % width as usize;
            let y = index / width as usize;
            pixel[0] = (x * 255 / width as usize) as u8;
            pixel[1] = (y * 255 / height as usize) as u8;
            pixel[2] = 90;
            pixel[3] = (x + y) as u8; // alpha is ignored by the backdrop
        }
        let (sw, sh, small) = backdrop_blur(width, height, &frame).expect("blur");
        assert!(sw <= 192 && sh <= 192);
        assert_eq!(small.len(), (sw * sh * 4) as usize);
        assert!(small.chunks_exact(4).all(|pixel| pixel[3] == 255));
        assert!(backdrop_blur(3, 3, &[0; 36]).is_none());
    }
}

#[cfg(test)]
mod equiv_tests;
