//! Monochrome icon set embedded from Tabler Icons (MIT, see
//! `assets/icons/LICENSE`). Each icon is painted as an alpha mask and tinted
//! with the element's text colour, so the theme decides the final colour.

use gpui::prelude::*;
use gpui::{Svg, px, rgb, svg};

/// Muted foreground used when a call site does not pick a colour.
const DEFAULT_TINT: u32 = 0xaec4d6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Play,
    Pause,
    SkipStart,
    SkipEnd,
    StepBack,
    StepForward,
    Loop,
    Undo,
    Redo,
    Split,
    Trash,
    Duplicate,
    Plus,
    Minus,
    Close,
    Check,
    Folder,
    Save,
    Import,
    Export,
    Movie,
    Photo,
    Music,
    Waveform,
    ZoomIn,
    ZoomOut,
    Fit,
    Maximize,
    Minimize,
    PanelLeft,
    PanelBottom,
    Grid,
    Eye,
    EyeOff,
    Lock,
    Unlock,
    Solo,
    Volume,
    Mute,
    Settings,
    Adjust,
    Keyframe,
    Magnet,
    AspectRatio,
    Info,
    Warning,
    Success,
    Spinner,
    SpinnerQuarter,
    ExternalLink,
    Move,
    Rotate,
    Clock,
    Cpu,
    Display,
    Stack,
    Layers,
    ChevronDown,
    ChevronRight,
    Palette,
    ColorPicker,
    Bolt,
    Database,
    Replace,
}

impl Icon {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Icon::Play => include_bytes!("../assets/icons/player-play.svg"),
            Icon::Pause => include_bytes!("../assets/icons/player-pause.svg"),
            Icon::SkipStart => include_bytes!("../assets/icons/player-track-prev.svg"),
            Icon::SkipEnd => include_bytes!("../assets/icons/player-track-next.svg"),
            Icon::StepBack => include_bytes!("../assets/icons/player-skip-back.svg"),
            Icon::StepForward => include_bytes!("../assets/icons/player-skip-forward.svg"),
            Icon::Loop => include_bytes!("../assets/icons/repeat.svg"),
            Icon::Undo => include_bytes!("../assets/icons/arrow-back-up.svg"),
            Icon::Redo => include_bytes!("../assets/icons/arrow-forward-up.svg"),
            Icon::Split => include_bytes!("../assets/icons/scissors.svg"),
            Icon::Trash => include_bytes!("../assets/icons/trash.svg"),
            Icon::Duplicate => include_bytes!("../assets/icons/copy.svg"),
            Icon::Plus => include_bytes!("../assets/icons/plus.svg"),
            Icon::Minus => include_bytes!("../assets/icons/minus.svg"),
            Icon::Close => include_bytes!("../assets/icons/x.svg"),
            Icon::Check => include_bytes!("../assets/icons/check.svg"),
            Icon::Folder => include_bytes!("../assets/icons/folder-open.svg"),
            Icon::Save => include_bytes!("../assets/icons/device-floppy.svg"),
            Icon::Import => include_bytes!("../assets/icons/download.svg"),
            Icon::Export => include_bytes!("../assets/icons/upload.svg"),
            Icon::Movie => include_bytes!("../assets/icons/movie.svg"),
            Icon::Photo => include_bytes!("../assets/icons/photo.svg"),
            Icon::Music => include_bytes!("../assets/icons/music.svg"),
            Icon::Waveform => include_bytes!("../assets/icons/wave-sine.svg"),
            Icon::ZoomIn => include_bytes!("../assets/icons/zoom-in.svg"),
            Icon::ZoomOut => include_bytes!("../assets/icons/zoom-out.svg"),
            Icon::Fit => include_bytes!("../assets/icons/arrows-maximize.svg"),
            Icon::Maximize => include_bytes!("../assets/icons/maximize.svg"),
            Icon::Minimize => include_bytes!("../assets/icons/minus.svg"),
            Icon::PanelLeft => include_bytes!("../assets/icons/layout-sidebar.svg"),
            Icon::PanelBottom => include_bytes!("../assets/icons/layout-bottombar.svg"),
            Icon::Grid => include_bytes!("../assets/icons/layout-grid.svg"),
            Icon::Eye => include_bytes!("../assets/icons/eye.svg"),
            Icon::EyeOff => include_bytes!("../assets/icons/eye-off.svg"),
            Icon::Lock => include_bytes!("../assets/icons/lock.svg"),
            Icon::Unlock => include_bytes!("../assets/icons/lock-open.svg"),
            Icon::Solo => include_bytes!("../assets/icons/headphones.svg"),
            Icon::Volume => include_bytes!("../assets/icons/volume.svg"),
            Icon::Mute => include_bytes!("../assets/icons/volume-off.svg"),
            Icon::Settings => include_bytes!("../assets/icons/settings.svg"),
            Icon::Adjust => include_bytes!("../assets/icons/adjustments.svg"),
            Icon::Keyframe => include_bytes!("../assets/icons/diamond.svg"),
            Icon::Magnet => include_bytes!("../assets/icons/magnet.svg"),
            Icon::AspectRatio => include_bytes!("../assets/icons/aspect-ratio.svg"),
            Icon::Info => include_bytes!("../assets/icons/info-circle.svg"),
            Icon::Warning => include_bytes!("../assets/icons/alert-triangle.svg"),
            Icon::Success => include_bytes!("../assets/icons/circle-check.svg"),
            Icon::Spinner => include_bytes!("../assets/icons/loader-2.svg"),
            Icon::SpinnerQuarter => include_bytes!("../assets/icons/loader-quarter.svg"),
            Icon::ExternalLink => include_bytes!("../assets/icons/external-link.svg"),
            Icon::Move => include_bytes!("../assets/icons/arrows-move.svg"),
            Icon::Rotate => include_bytes!("../assets/icons/rotate-clockwise.svg"),
            Icon::Clock => include_bytes!("../assets/icons/clock.svg"),
            Icon::Cpu => include_bytes!("../assets/icons/cpu.svg"),
            Icon::Display => include_bytes!("../assets/icons/device-desktop.svg"),
            Icon::Stack => include_bytes!("../assets/icons/stack-2.svg"),
            Icon::Layers => include_bytes!("../assets/icons/layers-intersect.svg"),
            Icon::ChevronDown => include_bytes!("../assets/icons/chevron-down.svg"),
            Icon::ChevronRight => include_bytes!("../assets/icons/chevron-right.svg"),
            Icon::Palette => include_bytes!("../assets/icons/palette.svg"),
            Icon::ColorPicker => include_bytes!("../assets/icons/color-picker.svg"),
            Icon::Bolt => include_bytes!("../assets/icons/bolt.svg"),
            Icon::Database => include_bytes!("../assets/icons/database.svg"),
            Icon::Replace => include_bytes!("../assets/icons/refresh.svg"),
        }
    }

    /// Icon element at the given square size.
    ///
    /// GPUI paints an SVG from its own resolved text style, so a default tint is
    /// applied here; call `.text_color(..)` afterwards to override it.
    pub fn el(self, size: f32) -> Svg {
        svg()
            .data(self.bytes())
            .w(px(size))
            .h(px(size))
            .text_color(rgb(DEFAULT_TINT))
    }
}
