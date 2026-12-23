//! Hover-scrub sprite decoding, BGRA frame conversion, and GPUI bounds capture.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, RenderImage, Style, Window,
};
use image::GenericImageView as _;
use smallvec::SmallVec;
use tapelib_core::id::ContentId;
use tapelib_workbench::player::VideoFrame;
use tapelib_workbench::session::SpriteSheet;

/// Decoded hover-scrub frame set: sparse slots (default 20 = every 5%) filled incrementally as
/// frames stream in from `/v1/contents/{cid}/scrub-stream`.
#[derive(Clone)]
pub struct ScrubSprite {
    pub frames: Vec<Option<Arc<RenderImage>>>,
    pub loaded: usize,
    pub source: String,
}

impl std::fmt::Debug for ScrubSprite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrubSprite")
            .field("loaded", &self.loaded)
            .field("total", &self.frames.len())
            .field("source", &self.source)
            .finish()
    }
}

impl ScrubSprite {
    /// Creates an empty sparse scrub slot array for `total` frames.
    #[must_use]
    pub fn with_total(total: usize, source: impl Into<String>) -> Self {
        Self {
            frames: vec![None; total.max(1)],
            loaded: 0,
            source: source.into(),
        }
    }

    /// Inserts one streamed frame at `index`, resizing slots if `total` changed.
    pub fn insert_frame(&mut self, index: usize, total: usize, img: Arc<RenderImage>) {
        let target_len = total.max(index + 1);
        if self.frames.len() < target_len {
            self.frames.resize(target_len, None);
        }
        if self.frames[index].is_none() {
            self.loaded += 1;
        }
        self.frames[index] = Some(img);
    }

    /// Returns the nearest loaded frame for normalized horizontal position `frac` in `0.0..=1.0`,
    /// smoothly refining from 25% -> 10% -> 5% as frames stream in.
    #[must_use]
    pub fn frame_at(&self, frac: f32) -> Option<Arc<RenderImage>> {
        if self.frames.is_empty() || self.loaded == 0 {
            return None;
        }
        let n = self.frames.len();
        let clamped = frac.clamp(0.0, 0.999_999);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let target = ((clamped * n as f32).floor() as usize).min(n - 1);
        if let Some(img) = &self.frames[target] {
            return Some(Arc::clone(img));
        }
        for d in 1..n {
            if target >= d
                && let Some(img) = &self.frames[target - d]
            {
                return Some(Arc::clone(img));
            }
            if target + d < n
                && let Some(img) = &self.frames[target + d]
            {
                return Some(Arc::clone(img));
            }
        }
        None
    }
}

/// Decodes a single JPEG contact sheet into individual GPU-ready BGRA tiles.
#[must_use]
pub fn decode_sprite_sheet(sheet: &SpriteSheet) -> Option<ScrubSprite> {
    let mut bgra = image::load_from_memory(&sheet.jpeg).ok()?.into_rgba8();
    // GPUI expects BGRA pixel order inside `image::Frame`.
    for px in bgra.pixels_mut() {
        px.0.swap(0, 2);
    }
    let cols = sheet.columns.max(1);
    let rows = sheet.rows.max(1);
    let tw = (bgra.width() / cols).max(1);
    let th = (bgra.height() / rows).max(1);
    let total = sheet.count.clamp(1, cols * rows);
    let mut frames = Vec::with_capacity(total as usize);
    for i in 0..total {
        let col = i % cols;
        let row = i / cols;
        let x = col * tw;
        let y = row * th;
        if x + tw > bgra.width() || y + th > bgra.height() {
            break;
        }
        let tile = bgra.view(x, y, tw, th).to_image();
        let frame = image::Frame::new(tile);
        frames.push(Some(Arc::new(RenderImage::new(SmallVec::from_elem(
            frame, 1,
        )))));
    }
    let loaded = frames.len();
    if loaded == 0 {
        return None;
    }
    Some(ScrubSprite {
        frames,
        loaded,
        source: sheet.source.clone(),
    })
}

/// Wraps a tight BGRA [`VideoFrame`] from GStreamer into a GPUI [`RenderImage`] with no pixel swap.
#[must_use]
pub fn bgra_frame_to_render_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    let img = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra.clone())?;
    let gframe = image::Frame::new(img);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(gframe, 1))))
}

/// Identifies a painted region whose screen bounds we track for accurate scrub percentages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundsKey {
    CardThumb(ContentId),
    InspectorPreview,
    InspectorTimeline,
}

pub type BoundsMap = Rc<RefCell<HashMap<BoundsKey, Bounds<Pixels>>>>;

/// Computes normalized horizontal position (`0.0..=1.0`) of `mouse_x` inside `bounds`.
#[must_use]
pub fn x_frac(bounds: Bounds<Pixels>, mouse_x: Pixels) -> f32 {
    let w = f32::from(bounds.size.width).max(1.0);
    ((f32::from(mouse_x) - f32::from(bounds.origin.x)) / w).clamp(0.0, 1.0)
}

/// Invisible full-size overlay element that records its painted window-space [`Bounds`].
pub struct BoundsCapture {
    map: BoundsMap,
    key: BoundsKey,
}

impl BoundsCapture {
    #[must_use]
    pub fn new(map: BoundsMap, key: BoundsKey) -> Self {
        Self { map, key }
    }
}

impl IntoElement for BoundsCapture {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for BoundsCapture {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style {
            position: gpui::Position::Absolute,
            ..Style::default()
        };
        style.inset.top = gpui::px(0.0).into();
        style.inset.right = gpui::px(0.0).into();
        style.inset.bottom = gpui::px(0.0).into();
        style.inset.left = gpui::px(0.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        self.map.borrow_mut().insert(self.key, bounds);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        self.map.borrow_mut().insert(self.key, bounds);
    }
}
