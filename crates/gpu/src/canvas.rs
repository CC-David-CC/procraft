//! The canvas on the GPU: a texture per layer, the stroke being drawn, the composite, and the
//! undo history (pixels and document structure).
//!
//! Calls queue work; [`Canvas::render`] records and submits it in order, recomposites what
//! changed and, given a target, draws the canvas to it.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};

use procraft_engine::animation::{self, FrameLook};
use procraft_engine::brush::{BRUSH_BEHIND, Brush, GRAIN_LINEAR_HEIGHT, GrainMode, Rendering, Source, run_out};
use procraft_engine::document::{BlendMode, Document, Layer, LayerId, LayerKind};
use procraft_engine::geom::{Affine, IRect};
use procraft_engine::stroke::{MOST_ROUNDNESS, PickUp, Stamp};
use procraft_engine::textures::{self, GrayImage, TEXTURE_SIZE};

use wgpu::util::DeviceExt;

use crate::{Gpu, GpuError};

mod fragments;
pub(crate) mod plugin_filter;
pub(crate) mod plugin_picture;
mod rewind;
mod smudge;
mod store;

pub use store::{LayerStore, STORE_LIT};

const LAYER_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The id the next canvas made takes (see [`Canvas::id`]).
static NEXT_CANVAS: AtomicU64 = AtomicU64::new(1);

/// The most textures the canvas's size kept for reuse (see `Canvas::spares`).
const SPARES_KEPT: usize = 1;
/// How many pixels of a row or column each pixel of a layer's bounds lines stands for (as
/// `bounds.wgsl` has it).
const BOUNDS_STRETCH: u32 = 512;
/// Half floats, so a stroke's build-up from many faint stamps doesn't band (where the GPU draws
/// into them: see [`Abilities::stroke_format`]).
const STROKE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Every draw gets its own slot in the uniform buffer (dynamic offsets are 256-byte aligned).
const SLOT: u64 = 256;
/// The Multiply blend mode's number.
const MULTIPLY_MODE: u32 = 1;
/// Set in a layer uniform's `stroke_blend` (over the blend mode's number): luminance blending.
const STROKE_LUMINANCE: u32 = 0x100;

/// The largest uniform block a shader reads.
const UNIFORM_SIZE: u64 = 176;
const _: () = assert!(
    size_of::<LayerUniform>() as u64 <= UNIFORM_SIZE
        && size_of::<StampUniform>() as u64 <= UNIFORM_SIZE
        && size_of::<FilterUniform>() as u64 <= UNIFORM_SIZE
        && size_of::<DisplayUniform>() as u64 <= UNIFORM_SIZE,
    "a uniform block outgrew its binding"
);

/// `s` given in another canvas's pixels, as drawn on one `k` times as big whose top left is at
/// `origin` of those: where it is, and its moving grain with it (its size is scaled as it is drawn,
/// see [`scaled_radius`]).
fn scaled_stamp(s: &Stamp, origin: [f32; 2], k: f32) -> Stamp {
    let mut s = *s;
    s.center = procraft_engine::geom::Vec2::new((s.center.x - origin[0]) * k, (s.center.y - origin[1]) * k);
    s.grain_offset = s.grain_offset * k;
    s.grain_size *= k;
    s.distance *= k;
    s
}

/// How far past its radius a stamp's shape reaches where it is drawn: half a pixel of the round
/// tip's rim, or the shape's quad's reach (as `stamp.wgsl` has them).
fn stamp_rim(style: &StrokeStyle) -> f32 {
    if style.shape.is_some() { std::f32::consts::FRAC_1_SQRT_2 } else { 0.5 }
}

/// A stamp drawn at `radius` (its rim past that) on a canvas, as drawn `k` times as big: its edge,
/// rim and all, as far out, the rim itself a pixel of the bigger one.
fn scaled_radius(style: &StrokeStyle, radius: f32, k: f32) -> f32 {
    let rim = stamp_rim(style);
    ((radius + rim) * k - rim).max(0.0)
}

/// The vertex layout of a warp mesh corner: where it goes, and where it came from (pixels).
const MESH_ATTRIBUTES: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2];

/// The vertex layout of a stamp instance (stroke stamps and the predicted tail).
const STAMP_ATTRIBUTES: [wgpu::VertexAttribute; 13] = wgpu::vertex_attr_array![
    0 => Float32x2, 1 => Float32, 2 => Float32, 3 => Float32, 4 => Float32, 5 => Float32x2, 6 => Float32x2, 7 => Float32x4,
    8 => Float32x4, 9 => Float32x4, 10 => Float32, 11 => Float32, 12 => Float32x4
];

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct OverlayUniform {
    m0: [f32; 4],
    m1: [f32; 4],
    color: [f32; 4],
    shape: i32,
    srgb: u32,
    shape_lod_cap: f32,
    _pad: u32,
}
/// The most painting sent to the GPU as one piece of work, by [`stamp_work`]. A driver stops work
/// that runs too long and takes the device, and all it holds, with it: an Adreno 750 did at under
/// three seconds, which a long stroke's redrawing at its end took as one piece, and a slower GPU
/// is there with a much shorter stroke. This much is a thousandth of a second on that Adreno, so
/// a fair margin even at a hundredth of its speed. Much less costs more than it saves: a tiled
/// GPU can read and write the whole stroke for each piece.
const WORK_AT_ONCE: u64 = 64 << 20;
/// The most of an open stroke's stamps kept as laid (see [`Canvas::replace_stamps`]): past it, a
/// stroke redrawn is laid whole. A stamp is about 140 bytes.
const LAID_KEPT_MOST: usize = 1 << 17;
/// The most stamps one render uploads (the rest in renders after it, at once): a long stroke's end
/// redraws all of it, and its millions of stamps in one buffer could pass the most the GPU makes,
/// leaving no buffer to draw this or any later stroke with. 1M stamps take about 100 MB.
const STAMPS_AT_ONCE: u64 = 1 << 20;
/// How long a render that shows the canvas spends laying a stroke laid again whole as it ends
/// (its end taper reaching back over paint laid in place) before leaving the rest to the next, the
/// picture shown as it was until it is all laid: laid in one render, a long stroke of wet paint
/// held the canvas, and every touch waiting on it, for a tenth of a second or more.
const RELAY_AT_ONCE: std::time::Duration = std::time::Duration::from_millis(6);
/// How long the GPU may go on with a render's share of a stroke laid again as it ends after the
/// render has sent it, ms: what is recorded in [`RELAY_AT_ONCE`] took a GPU 30 to 150 ms a frame on
/// a big brush, frames running that long. A render whose share the GPU went on with for more than
/// [`RELAY_BEHIND`] times this (seen as the next begins) is followed by renders laying as much less
/// as takes it this long; while it keeps up, all that [`RELAY_AT_ONCE`] records is laid (each
/// frame's own work, which isn't the stroke's, takes some of the while: holding the stroke to it
/// alone left it a sliver a frame).
const RELAY_GPU_MS: f64 = 16.0;
const RELAY_BEHIND: f64 = 2.0;
/// The least work of a stroke laid again a render lays however slow the GPU seems: some big
/// stamps (see [`stamp_work`]).
const RELAY_LEAST: u64 = 16 << 20;
/// A render laying a stroke again sends what it has recorded each time this long has gone into
/// recording it, so the GPU works on it while the rest is recorded (rather than after it all).
const RELAY_SEND_EVERY: std::time::Duration = std::time::Duration::from_micros(1500);
/// How much GPU time a render that shows the canvas gives paint laid in place (smudging, wet paint),
/// ms, by how fast the GPU got through such work before: the rest waits for the renders after. Laid
/// all at once, a stroke whose GPU fell behind the pen laid more in each frame, so each frame took
/// longer and laid more again, until one held the GPU past its timeout (the device lost, the app
/// gone) or the canvas for seconds: now it falls behind the pen evenly instead, and catches up.
const IN_PLACE_FRAME_MS: f64 = 33.0;
/// The least work of paint laid in place a render lays however slow the GPU seems (see
/// [`WORK_AT_ONCE`]): a few stamps of a big wet brush (a GPU's speed seen late, or with other work,
/// can seem slower than it is).
const IN_PLACE_LEAST: u64 = WORK_AT_ONCE;
/// What a stamp counts for besides the pixels it covers; and a stamp painted in place, a compute
/// pass for each, for each pixel and for itself.
const STAMP_WORK: u64 = 1 << 10;
const IN_PLACE_PIXEL_WORK: u64 = 16;
const IN_PLACE_STAMP_WORK: u64 = 256 << 10;
/// The most painting a paced canvas (see [`Canvas::pace`]) sends as one piece, by [`stamp_work`]:
/// a sixteenth of [`WORK_AT_ONCE`], short on a weak GPU even where a wet brush's paint costs far
/// more than its share. A weak GPU took seconds over a wet brush's sample stroke sent as a few
/// pieces at once, and the window's frames waited behind them. (Cut by the work alone, not by how
/// long pieces take, the pieces and what they lay are the same each time.)
const PACED_WORK: u64 = WORK_AT_ONCE / 16;
/// The longest a paced canvas waits for a piece (a device lost or stopped never finishes it).
const PACED_WAIT_MOST: std::time::Duration = std::time::Duration::from_secs(5);

/// Undo steps kept, and the most memory they may hold (their pixels and the selections they put
/// back): no more than half the layers' textures' budget, where there is one (a device of little
/// memory), so the history never leaves the layers worked on too little room to stay on the GPU;
/// but never less than the least (a budget that small isn't a device's).
const MAX_UNDO: usize = 100;
const MAX_UNDO_BYTES: u64 = 768 << 20;
const LEAST_UNDO_BYTES: u64 = 256 << 20;

/// A device of little memory (3 or 4 GB): its layers' textures given at most this much (a
/// quarter of its memory). There the history keeps its older steps' pixels compressed off the GPU
/// (see [`Canvas::pack_history`]), and the composite's caches have no second textures of their
/// own (see [`CachePicture`]).
const LOW_MEMORY_BUDGET: u64 = 1280 << 20;
/// On such a device, the newest steps the history keeps on the GPU, so undoing and redoing them
/// is as quick as ever: those whose pixels come to a quarter of the history's room, and two at
/// least.
const RECENT_HISTORY_SHARE: u64 = 4;
const RECENT_STEPS: usize = 2;
/// The most pixels one lot of the history's packing reads back, and the most regions (at least
/// one).
const PACK_AT_ONCE: u64 = 32 << 20;
const PACK_MOST_READS: usize = 16;

/// How a transformed layer is resampled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resample {
    Nearest,
    Bilinear,
    Bicubic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeTool {
    Paint,
    Erase,
    /// Drags colour along: the layer itself changes as the stroke goes.
    Smudge,
    /// The stroke's pixels take the layer's place where they reach (their alpha marked by 1): what
    /// a change made elsewhere brings back to the layer. Drawn in, never stamped.
    Laid,
}

/// How a stroke is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StrokeStyle {
    pub tool: StrokeTool,
    /// sRGB, 0..1.
    pub color: [f32; 3],
    /// The stroke's opacity: its stamps build up to at most this.
    pub opacity: f32,
    /// The round tip's hardness, 0..1.
    pub hardness: f32,
    /// The layer's alpha lock when the stroke began: paint only recolours existing pixels.
    pub preserve_alpha: bool,
    /// A shape image, or none for the round tip.
    pub shape: Option<u32>,
    /// A grain image, or none.
    pub grain: Option<u32>,
    pub grain_mode: GrainMode,
    /// One grain tile on the canvas, pixels.
    pub grain_scale: f32,
    pub grain_depth: f32,
    pub rendering: Rendering,
    /// Smudge: the brush's smudge pull, 0..1. At each stamp the brush keeps this to the power
    /// 1/8 of the colour it carries (times its pressure curve), and picks up the rest.
    pub pull: f32,
    /// How much the stroke's paint pools at its edges (wet edges), and burns the paint it goes
    /// over where it is thin (burnt edges), 0..1.
    pub wet_edges: f32,
    pub burnt_edges: f32,
    /// Where the stroke's coverage turns fully on or off (0..1), or none if negative.
    pub alpha_threshold: f32,
    /// The grain made lighter or darker, and of more or less contrast, −1..1.
    pub grain_brightness: f32,
    pub grain_contrast: f32,
    /// Wet mix: how much of the colour under the brush mixes into its paint, 0..1; none paints
    /// plainly.
    pub wet_pull: Option<f32>,
    /// Wet paint mixes with the layer as it was before the stroke (a glaze), not with the stroke
    /// as it goes (a blending mode).
    pub wet_from_before: bool,
    /// A smudge picks up from the image as last shown (every layer), not from its layer alone.
    pub from_image: bool,
    /// Wet mix: how many stamps' worth of paint the brush holds; none never runs out.
    pub load: f32,
    /// Wet mix: water in the paint, 0..1: it goes on thinner.
    pub dilution: f32,
    /// The brush's fall off, 0..1: the paint it mixes in runs out along the stroke as its stamps
    /// fade.
    pub falloff: f32,
    /// Wet mix: how hard the paint goes on over what is there (less of it pulled in), its grade
    /// (how much of its mixture each stamp lays down, -1..1), how blurred what it lays down is,
    /// and how much the pull varies from stamp to stamp; each 0..1 but the grade.
    pub attack: f32,
    /// How far wet paint's stamps lay, by the opacity slider (see [`StrokeStyle::wetness_at`]);
    /// 1 at full.
    pub wetness: f32,
    pub grade: f32,
    pub blur: f32,
    pub wet_jitter: f32,
    /// How the stroke blends into its layer: a blend mode's number (0 is Normal, in the order of
    /// `BlendMode`).
    pub blend: u32,
    /// Wet mix: how much the blur varies from stamp to stamp, 0..1.
    pub blur_jitter: f32,
    /// How the grain combines with the shape, and the burnt edges with the stroke (blend modes'
    /// numbers; both multiply as they start).
    pub grain_blend: u32,
    pub burnt_blend: u32,
    /// The grain turned, radians.
    pub grain_rotation: f32,
    /// Where a grain fixed to the canvas starts, in tiles each way: a place of the stroke's own,
    /// for a fill whose brush's grain starts somewhere new each stroke; [0, 0] for any other.
    pub grain_start: [f32; 2],
    /// No grain filtering: the grain read pixel by pixel, sharp, as from a finer image.
    pub grain_sharp: bool,
    /// A brush file's grain to read in place of the brush images (see
    /// [`Canvas::use_full_grain`]), and pixels a side of the image the grain is read from.
    pub full_grain: Option<u64>,
    pub grain_side: f32,
    /// The brush file's shape it reads at its own size, if it does (see
    /// [`Canvas::use_full_shape`]), and what its shapes are.
    pub full_shape: Option<u64>,
    pub tip_kind: TipKind,
    /// No shape filtering: the shape image read pixel by pixel, its edges and specks hard.
    pub shape_sharp: bool,
    /// The coarsest mip level a small stamp reads its shape from, so a thin shape keeps its
    /// strength however small the stamp.
    pub shape_lod_cap: f32,
    /// The secondary colour (sRGB, 0..1), mixed in as far as each stamp says.
    pub secondary: [f32; 3],
    /// Drawn as a brush preview (the studio's drawing pad, the library's strokes), which burns
    /// nothing and, on the pad, draws wet edges only as a firmer rim.
    pub preview: bool,
    /// Drawn as the library's sample stroke (a preview, not the pad): its wet edges pool as they
    /// do on the canvas.
    pub sample: bool,
    /// Luminance blending: the stroke mixed into its layer by its coverage in squared colour
    /// (nearer to light), not as the colour's numbers are.
    pub luminance: bool,
    /// Dry paint laid in place, each pixel taking paint only as far as it has room left (see
    /// `Brush::laid_in_place`).
    pub laid_in_place: bool,
    /// What a smudge's stroke keeps with its layer between strokes, painting into that rather than
    /// the layer (see [`LayerStore`]): a store's kind ([`STORE_LIT`]), or 0 for none.
    pub store: u32,
}

impl StrokeStyle {
    /// Whether the stroke changes its layer as it goes (smudging, painting wet) rather than
    /// building up in the stroke texture.
    pub fn in_place(&self) -> bool {
        self.tool == StrokeTool::Smudge || self.paints_in_place()
    }

    /// Whether a dual brush's second can go with the stroke: not with a smudge (paint laid in
    /// place, dry or wet, is put together with it, see `cs_synthesize`).
    pub fn takes_second(&self) -> bool {
        self.tool != StrokeTool::Smudge
    }

    /// The style as a dual brush's second: only coverage, drawn apart into its own texture, so
    /// never laid in place or mixed wet, whatever its own settings say.
    pub fn as_second(self) -> StrokeStyle {
        StrokeStyle { laid_in_place: false, wet_pull: None, wet_from_before: false, ..self }
    }

    /// The style as a stroke that fills what its path encloses (see [`Canvas::fill_stroke`]):
    /// built up in the stroke texture, dry, never in place; its grain fixed to the canvas (a fill
    /// has no stamps for a moving one to travel with); no edges of its own, no threshold.
    pub fn as_fill(self) -> StrokeStyle {
        StrokeStyle {
            laid_in_place: false,
            wet_edges: 0.0,
            burnt_edges: 0.0,
            alpha_threshold: -1.0,
            grain_mode: GrainMode::Texturized,
            ..self.dry()
        }
    }

    /// The style without its wet mix: dry, as the brush would be with none set (a preview that
    /// shows it dry).
    pub fn dry(self) -> StrokeStyle {
        StrokeStyle {
            wet_pull: None,
            wet_from_before: false,
            load: 0.0,
            dilution: 0.0,
            attack: 0.0,
            grade: 0.0,
            blur: 0.0,
            wet_jitter: 0.0,
            blur_jitter: 0.0,
            ..self
        }
    }

    /// Whether the stroke paints its layer as it goes: wet paint, or dry paint laid in place.
    pub fn paints_in_place(&self) -> bool {
        self.tool == StrokeTool::Paint && (self.wet_pull.is_some() || self.laid_in_place)
    }

    /// A plain hard round stroke.
    pub fn new(tool: StrokeTool, color: [f32; 3], opacity: f32) -> StrokeStyle {
        StrokeStyle {
            tool,
            color,
            opacity,
            hardness: 1.0,
            preserve_alpha: false,
            shape: None,
            grain: None,
            grain_mode: GrainMode::Texturized,
            grain_scale: 256.0,
            grain_depth: 0.0,
            rendering: Rendering::BuildUp,
            pull: NEW_SMUDGE_PULL,
            wet_edges: 0.0,
            burnt_edges: 0.0,
            alpha_threshold: -1.0,
            grain_brightness: 0.0,
            grain_contrast: 0.0,
            wet_pull: None,
            wet_from_before: false,
            from_image: false,
            load: 0.0,
            dilution: 0.0,
            falloff: 0.0,
            attack: 0.0,
            wetness: 1.0,
            grade: 0.0,
            blur: 0.0,
            wet_jitter: 0.0,
            blend: 0,
            blur_jitter: 0.0,
            grain_blend: MULTIPLY_MODE,
            burnt_blend: MULTIPLY_MODE,
            grain_rotation: 0.0,
            grain_start: [0.0; 2],
            grain_sharp: false,
            full_grain: None,
            grain_side: TEXTURE_SIZE as f32,
            full_shape: None,
            tip_kind: TipKind::Mask,
            shape_sharp: false,
            shape_lod_cap: SHAPE_LOD_CAP,
            secondary: [1.0, 1.0, 1.0],
            preview: false,
            sample: false,
            luminance: false,
            laid_in_place: false,
            store: 0,
        }
    }

    /// A stroke drawn with `brush`'s shape, grain and rendering.
    pub fn for_brush(
        brush: &Brush,
        tool: StrokeTool,
        color: [f32; 3],
        opacity: f32,
        preserve_alpha: bool,
    ) -> StrokeStyle {
        let wet = brush.mixes_wet();
        StrokeStyle {
            tool,
            color,
            opacity,
            hardness: brush.hardness,
            preserve_alpha,
            shape: brush.shape.image,
            grain: brush.grain.image.filter(|_| brush.grain.depth > 0.0),
            // a grain fixed to the canvas going on stamp by stamp goes the moving grain's way, each
            // stamp reading it where it lands
            grain_mode: if brush.grain_each_stamp() { GrainMode::Moving } else { brush.grain.mode },
            grain_scale: brush.grain_tile().max(1.0),
            grain_depth: brush.grain.depth.clamp(0.0, 1.0),
            rendering: brush.rendering,
            pull: brush.setting("smudge_pull").clamp(0.0, 1.0),
            wet_edges: brush.setting("wet_edges").clamp(0.0, 1.0),
            burnt_edges: brush.setting("burnt_edges").clamp(0.0, 1.0),
            alpha_threshold: if brush.setting("alpha_threshold") >= 0.5 {
                brush.setting("alpha_threshold_amount").clamp(0.0, 1.0)
            } else {
                -1.0
            },
            grain_brightness: brush.setting("grain_brightness").clamp(-1.0, 1.0),
            grain_contrast: brush.setting("grain_contrast").clamp(-1.0, 1.0),
            // wet mix once any of its settings is set
            wet_pull: wet.then(|| brush.setting("wet_pull").clamp(0.0, 1.0)),
            wet_from_before: wet && !brush.mixes_with_stroke(),
            from_image: false,
            load: if wet { brush.setting("wet_charge").clamp(0.0, 1.0) } else { 0.0 },
            dilution: if wet { brush.setting("wet_dilution").clamp(0.0, 1.0) } else { 0.0 },
            falloff: brush.setting("falloff").clamp(0.0, 1.0),
            attack: if wet { brush.setting("wet_attack").clamp(0.0, 1.0) } else { 0.0 },
            wetness: 1.0,
            // the grade goes both ways (below 0 the stamps lay down less than their mixture)
            grade: if wet { brush.setting("wet_grade").clamp(-1.0, 1.0) } else { 0.0 },
            blur: if wet { brush.setting("wet_blur").clamp(0.0, 1.0) } else { 0.0 },
            wet_jitter: if wet { brush.setting("wet_jitter").clamp(0.0, 1.0) } else { 0.0 },
            blend: brush.setting("blend_mode").round().clamp(0.0, BRUSH_BEHIND as f32) as u32,
            blur_jitter: if wet { brush.setting("wet_blur_jitter").clamp(0.0, 1.0) } else { 0.0 },
            grain_blend: brush.setting("grain_blend").round().clamp(0.0, GRAIN_LINEAR_HEIGHT as f32) as u32,
            burnt_blend: brush.setting("burnt_blend").round().clamp(0.0, BRUSH_BEHIND as f32) as u32,
            // a brush's rotation turns its grain the other way to the shaders' angle
            // the editors' turn of the image, the whole grain with it (the rotation control is
            // each stamp's own: `Stamp::grain_turn`)
            grain_rotation: brush.setting("grain_turn").clamp(-1.0, 1.0) * std::f32::consts::PI,
            grain_start: [0.0; 2],
            grain_sharp: brush.setting("grain_filtering") < 0.5,
            full_grain: None,
            grain_side: TEXTURE_SIZE as f32,
            full_shape: None,
            tip_kind: TipKind::Mask,
            shape_sharp: brush.setting("shape_filtering") < 0.5,
            shape_lod_cap: if brush.setting("shape_filtering").round() == 1.0 {
                SHAPE_LOD_CAP_CLASSIC
            } else {
                SHAPE_LOD_CAP
            },
            secondary: [1.0, 1.0, 1.0],
            preview: false,
            sample: false,
            luminance: brush.setting("luminance_blending") >= 0.5,
            laid_in_place: tool == StrokeTool::Paint && brush.laid_in_place(),
            store: 0,
        }
    }

    /// How far wet paint's stamps lay at the opacity slider's `opacity`.
    pub fn wetness_at(opacity: f32) -> f32 {
        1.0 - (1.0 - opacity.clamp(0.0, 1.0)).powf(2.2)
    }

    /// The grain applied to each stamp (moving), as (layer, scale, depth).
    fn moving_grain(&self) -> Option<(u32, f32, f32)> {
        self.grain.filter(|_| self.grain_mode == GrainMode::Moving).map(|g| (g, self.grain_scale, self.grain_depth))
    }

    /// The grain applied to the whole stroke, fixed to the canvas (texturized).
    fn canvas_grain(&self) -> Option<(u32, f32, f32)> {
        self.grain.filter(|_| self.grain_mode == GrainMode::Texturized).map(|g| (g, self.grain_scale, self.grain_depth))
    }
}

/// A paper a plugin gives the canvas ([`Canvas::set_paper`]): a tile, `TEXTURE_SIZE` square, each
/// byte how high the paper stands there (rows from the top), repeated over the canvas, each of its
/// pixels `scale` canvas pixels across (0.25 to 16). Every stroke's paint is taken away where the
/// paper is low, as far as `strength` says (0 to 1: a hollow takes `strength` of it), and with a
/// `tooth` (0 to 1) only where it stands higher than `strength`, as sharply as that says; the
/// background shows `colour` (none: the artwork's own), its hollows darker as far as `depth` says
/// (0 to 1).
#[derive(Clone, Debug, PartialEq)]
pub struct CanvasPaper {
    pub tile: Vec<u8>,
    pub strength: f32,
    pub scale: f32,
    pub depth: f32,
    pub tooth: f32,
    pub colour: Option<[f32; 3]>,
}

/// Where [`Canvas::render`] draws the canvas.
pub struct Target<'a> {
    pub view: &'a wgpu::TextureView,
    pub format: wgpu::TextureFormat,
    /// Target size in pixels.
    pub size: (u32, u32),
    /// Canvas pixels to target pixels.
    pub to_screen: Affine,
    /// Colour around the canvas, sRGB 0..1.
    pub surround: [f32; 3],
    /// Lines over that colour, if any.
    pub grid: Option<SurroundGrid>,
    /// How the selection shows, while there is one.
    pub selection: Option<SelectionLook>,
    /// Frosted panels over the target, if any.
    pub backdrop: Option<Backdrop<'a>>,
    /// The canvas's colours to the target's colour space: a matrix in linear light (none when
    /// they are the same space).
    pub convert: Option<[[f32; 3]; 3]>,
    /// Or a table taking the canvas's colours to the target's (made by [`Canvas::display_lut`]),
    /// in place of the matrix.
    pub lut: Option<&'a DisplayLut>,
    /// Zoomed in to this many target pixels to a canvas pixel or more, each canvas pixel shows as
    /// a square of its own colour; less, smoothed between them. The screen's pixels per point
    /// makes them crisp from 100%; infinity keeps them smoothed.
    pub crisp_from: f32,
    /// A matrix the canvas's colours go through as the target shows them, in linear light (rows
    /// red, green and blue: three weights and what is added), such as [`GREY_LOOK`] for its values
    /// alone: the target's view only, never what is read or recorded from the canvas. None: as
    /// they are.
    pub look: Option<ViewLook>,
    /// Whether it shows the canvas traced while the layers but the current one are dimmed
    /// ([`Canvas::set_dim_others`]): the window's own view does; a second display or a loupe shows
    /// the canvas as it is.
    pub traced: bool,
}

/// A look a target shows the canvas through ([`Target::look`]): rows red, green and blue, each
/// three weights for a colour's linear red, green and blue, then what is added.
pub type ViewLook = [[f32; 4]; 3];

/// The canvas in perceptual greys: each colour as the grey of its Rec. 709 luminance (in linear
/// light, as the colour panel's HSY' luma is, so colours of one Y' show as one grey), as a soft
/// proof to a grey profile shows it, to judge its values.
pub const GREY_LOOK: ViewLook = [[0.2126, 0.7152, 0.0722, 0.0]; 3];

/// A colour table on the GPU for [`Target::lut`].
pub struct DisplayLut {
    bind: wgpu::BindGroup,
    /// Its own among the tables made while the app runs.
    id: u64,
}

/// Panels of frosted glass over the target: what is behind each region is blurred (Gaussian,
/// `sigma` target pixels) and drawn in its place, for a translucent panel to be drawn over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backdrop<'a> {
    /// Rounded rectangles in target pixels: left, top, right, bottom, corner radius, and how much
    /// the region shows (0..1, as its panel fades).
    pub regions: &'a [[f32; 6]],
    /// Regions likewise, drawn over those, where the glass is thin: what is behind only softens
    /// (about a tenth of `sigma`).
    pub windows: &'a [[f32; 6]],
    pub sigma: f32,
}

/// Draws a scene for [`Canvas::frost_over`] into the view given (cleared first), at the size
/// given.
pub type SmallScene<'s> = &'s mut dyn FnMut(&mut wgpu::CommandEncoder, &wgpu::TextureView, (u32, u32));

/// The backdrop's blur is this many texels wide (sigma) where it is worked out: the scene is
/// drawn that much smaller, and drawn back up as it is that's a window's softening. On a weak GPU
/// half that: a quarter of the texels, each blurred over half the taps (the blur as wide, its
/// picture coarser under it, which so wide a blur hides).
const BACKDROP_TEXELS: f32 = 5.0;
const BACKDROP_TEXELS_WEAK: f32 = 2.5;

/// The scene drawn small for frosted panels, half blurred, and blurred; and what it was drawn
/// for, while it still shows that (see [`Canvas::frost_ready`]).
struct BackdropGpu {
    size: (u32, u32),
    format: wgpu::TextureFormat,
    views: [wgpu::TextureView; 3],
    binds: [wgpu::BindGroup; 3],
    made: Option<FrostMade>,
}

/// What the glass's blurred scene was drawn for: the canvas where the target had it, its look and
/// the blur. While these stay and the composite hasn't changed near the glass, the scene is as it
/// would be drawn again, and is kept: a frame that only moves a stroke elsewhere on the canvas
/// draws no glass of its own.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrostMade {
    to_screen: Affine,
    k: f32,
    sigma: f32,
    surround: [f32; 3],
    convert: Option<[[f32; 3]; 3]>,
    /// The colour table's (see [`DisplayLut::id`]).
    lut: Option<u64>,
    look: Option<ViewLook>,
}

impl BackdropGpu {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        size: (u32, u32),
        format: wgpu::TextureFormat,
    ) -> BackdropGpu {
        let view = || {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("backdrop"),
                    size: extent(size.0, size.1),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let views = [view(), view(), view()];
        let binds = views.each_ref().map(|v| sampled_bind(device, layout, v, sampler));
        BackdropGpu { size, format, views, binds, made: None }
    }
}

/// Whether a change to the composite inside `changed` (canvas pixels), seen through `to_screen`,
/// shows in any of the glass's regions or windows that show: within `reach` target pixels of one
/// (how far the blur and its sampling spread it).
fn reaches_glass(changed: IRect, to_screen: Affine, reach: f32, backdrop: Backdrop<'_>) -> bool {
    if changed.is_empty() {
        return false;
    }
    let corners =
        [(changed.x0, changed.y0), (changed.x1, changed.y0), (changed.x0, changed.y1), (changed.x1, changed.y1)]
            .map(|(x, y)| to_screen.apply(procraft_engine::geom::Vec2::new(x as f32, y as f32)));
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for p in corners {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    // a map that can't be followed reaches everywhere
    if ![x0, y0, x1, y1, reach].iter().all(|v| v.is_finite()) {
        return true;
    }
    let (x0, y0, x1, y1) = (x0 - reach, y0 - reach, x1 + reach, y1 + reach);
    backdrop.regions.iter().chain(backdrop.windows).any(|&[rx0, ry0, rx1, ry1, _, alpha]| {
        // one that can't be read is drawn as nothing (see `draw_glass`)
        alpha > 0.0 && rx0 < x1 && x0 < rx1 && ry0 < y1 && y0 < ry1
    })
}

/// The glass [`Canvas::frost_ready`] worked out, `k` times smaller than the target of `size`, drawn
/// into `pass`: blurred into each region, and the small scene as it is into the windows.
#[allow(clippy::too_many_arguments)]
fn draw_glass(
    pass: &mut wgpu::RenderPass<'_>,
    frost: &wgpu::RenderPipeline,
    small: &BackdropGpu,
    uniform_bind: &wgpu::BindGroup,
    uniforms: &mut UniformData,
    backdrop: Backdrop<'_>,
    size: (u32, u32),
    k: f32,
) {
    let (tw, th) = (size.0.max(1) as f32, size.1.max(1) as f32);
    pass.set_pipeline(frost);
    for (bind, regions, window) in [(&small.binds[2], backdrop.regions, 0.0), (&small.binds[0], backdrop.windows, 1.0)]
    {
        pass.set_bind_group(0, bind, &[]);
        for &[x0, y0, x1, y1, corner, alpha] in regions {
            let usable = [x0, y0, x1, y1, corner, alpha].iter().all(|v| v.is_finite());
            if !usable || x1 <= x0 || y1 <= y0 || alpha <= 0.0 {
                continue;
            }
            let offset = uniforms.push(&BackdropUniform {
                v0: [x0, y0, x1, y1],
                v1: [corner, tw, th, k],
                v2: [alpha.min(1.0), window, 0.0, 0.0],
            });
            pass.set_bind_group(1, uniform_bind, &[offset]);
            pass.draw(0..6, 0..1);
        }
    }
}

/// How the selection shows over the canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SelectionLook {
    /// Bands over what is not selected.
    Stripes(Stripes),
    /// What is selected is multiplied by a colour (sRGB).
    Tint([f32; 3]),
    /// What is selected is covered by a colour (sRGB).
    Fill([f32; 3]),
}

/// Bands over the canvas outside the selection, dark and light by turns: one pair every `period`
/// target pixels (measured across), shifted `drift` pixels, at `coverage`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stripes {
    pub period: f32,
    pub drift: f32,
    pub coverage: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SelectionUniform {
    m0: [f32; 4],
    m1: [f32; 4],
    v: [f32; 4],
    mode: [f32; 4],
}

/// The selection on the GPU: its coverage, and that bound for drawing the stripes.
struct SelectionGpu {
    coverage: Vec<u8>,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
    /// Holds every pixel it has selected since it was made (it may hold more).
    bounds: IRect,
}

/// A colour shown filling what is selected on a layer, in that layer's place among the others
/// (those above it cover it, its opacity, blend mode and mask apply), its pixels left as they are
/// (see [`Canvas::set_fill_preview`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillPreview {
    pub layer: LayerId,
    /// The colour in the canvas's own colours (straight, 0..1).
    pub colour: [f32; 3],
    /// Only over the layer's paint, its alpha kept (as an alpha-locked layer is filled).
    pub alpha_lock: bool,
}

/// Grid lines around the canvas, fixed to the target: `width` pixels wide (their edges smoothed),
/// every `spacing` pixels across and down from one whose middle is at `origin`, none above `top`,
/// in `color` (sRGB 0..1). Or, where `picture` says (left, top, right and bottom, target pixels),
/// the canvas's surround picture in their place (see [`Canvas::set_surround_picture`]), while it
/// has one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SurroundGrid {
    pub spacing: f32,
    pub origin: [f32; 2],
    pub top: f32,
    pub width: f32,
    pub color: [f32; 3],
    pub picture: Option<[f32; 4]>,
}

/// A small premultiplied RGBA8 image (rows top to bottom).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A [`Thumbnail`] on its way back from the GPU: its copy is queued (under whatever lock guards
/// the canvas), its pixels waited for later, the lock let go ([`PendingThumbnail::pixels`]).
pub struct PendingThumbnail {
    width: u32,
    height: u32,
    read: Readback,
}

impl PendingThumbnail {
    /// The picture, once the GPU has copied it.
    pub fn pixels(self) -> Result<Thumbnail, GpuError> {
        Ok(Thumbnail { width: self.width, height: self.height, rgba: self.read.pixels()? })
    }
}

/// A layer thumbnail begun ([`Canvas::start_layer_thumbnail`]): the picture already, or the coarse
/// copy it is found in on its way back.
pub enum LayerThumbnailStep {
    Ready(Thumbnail),
    Coarse { pending: PendingThumbnail, mask: bool },
}

/// A layer thumbnail's region on its way back ([`Canvas::start_layer_thumbnail_fine`]), and what
/// to cut it to once it is.
pub struct FineThumbnail {
    pending: PendingThumbnail,
    /// Cut to what is painted once back (a mask's ink, else coverage), or left whole.
    cut_mask: Option<bool>,
}

impl FineThumbnail {
    /// The thumbnail, once the GPU has copied its region: cut to what is painted in it.
    pub fn pixels(self) -> Result<Thumbnail, GpuError> {
        let fine = self.pending.pixels()?;
        let painted = self.cut_mask.and_then(|mask| if mask { ink_bounds(&fine) } else { alpha_bounds(&fine) });
        Ok(match painted {
            Some(b) => crop(&fine, b),
            None => fine,
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct StampInstance {
    center: [f32; 2],
    radius: f32,
    alpha: f32,
    angle: f32,
    roundness: f32,
    grain_offset: [f32; 2],
    /// −1 where the shape is mirrored on that axis, else 1.
    flip: [f32; 2],
    /// The tint (see [`stamp_extras`]): the hue's turn, the saturation's keep and add, the
    /// brightness's keep.
    tint: [f32; 4],
    /// A moving grain's depth and tile size as multiples of the brush's (the size below 0 where
    /// the grain is read mirrored, see `Stamp::grain_mirrored`), the share of the secondary colour,
    /// and how far it fades down its shape's height (tilt gradation).
    look: [f32; 4],
    /// How hard the paint is pressed into a moving grain and how much that counts, and room for
    /// more.
    more: [f32; 4],
    /// The tint's brightness add.
    brightness_add: f32,
    /// How far the grain's patch turns (see `Stamp::grain_turn`).
    grain_turn: f32,
    /// Which shape image it is, counted on from the stroke's (see `Stamp::tip`), how strongly a
    /// lightness tip shows (`Stamp::lightness`) and its sharpness threshold (`Stamp::threshold`).
    tip: f32,
    lightness: f32,
    threshold: [f32; 2],
}

// (read as 28 floats a stamp by the shader laying stamps by their stroke's rule)
const _: () = assert!(size_of::<StampInstance>() == 28 * 4);

/// How much work stamp `s` is on a canvas `full`: the pixels it covers there, more for one
/// painted `in_place` (see [`WORK_AT_ONCE`]).
fn stamp_work(s: &StampInstance, full: IRect, in_place: bool) -> u64 {
    let at = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
    let reach = IRect::around(at, s.radius * s.roundness.max(1.0) * std::f32::consts::SQRT_2).intersect(full);
    let pixels = u64::from(reach.width()) * u64::from(reach.height());
    if in_place { pixels * IN_PLACE_PIXEL_WORK + IN_PLACE_STAMP_WORK } else { pixels + STAMP_WORK }
}

/// A stamp's (alpha, transfer) as its instance takes them: a capped stroke keeps its transfer
/// apart for its rule (see [`Canvas::lay_by_rule`]), or (drawn "over", `capped` false) takes it
/// into the alpha. A gradual stroke's stamp keeps its own alpha where its stroke takes the rule
/// `per_pixel`, and stands in for that rule at full cover anywhere else (over the canvas).
fn capped_alpha(style: &StrokeStyle, capped: bool, s: &Stamp, per_pixel: bool) -> (f32, f32) {
    let alpha = if per_pixel { s.alpha } else { s.over_alpha() }.clamp(0.0, 1.0);
    let transfer = if s.transfer.is_finite() { s.transfer.clamp(0.0, 1.0) } else { 1.0 };
    match (style.rendering, capped) {
        (Rendering::Capped, true) => (alpha, transfer),
        (Rendering::Capped, false) => (alpha * transfer, 1.0),
        _ => (alpha, 1.0),
    }
}

/// The pixels a side of a part of the canvas stamps laid by their stroke's rule are laid in at a
/// time (see [`Canvas::lay_by_rule`]), and of each of its tiles (as the shader takes them).
const RULE_PART: u32 = 1024;
const RULE_TILE: u32 = 16;

/// The rule a stroke's stamps take pixel by pixel, as the rule shader numbers it, where drawing
/// them "over" or keeping the strongest can't follow it: building up gradually (1), or towards
/// the transfer and never past it nor back (2).
fn by_rule(rendering: Rendering) -> Option<u32> {
    match rendering {
        Rendering::Gradual => Some(1),
        Rendering::Capped => Some(2),
        Rendering::BuildUp | Rendering::Strongest => None,
    }
}

/// How far a stamp's quad reaches on the canvas: a pixel past the stamp, turned any way.
fn quad_reach(s: &StampInstance) -> IRect {
    let at = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
    let r = s.radius.max(0.25) * s.roundness.max(1.0);
    IRect::around(at, (r + 1.0) * std::f32::consts::SQRT_2 + 1.0)
}

/// The lists of tiles the rule's passes read (see [`Canvas::lay_by_rule`]), kept from render to
/// render: each part of a render's work reads one of its own (the queue writes them all before
/// that work runs), taken in turn from `next`, each grown to the most a part has listed in it; and
/// each one's bind group, kept with what it binds. Past [`RULE_LISTS_KEPT`] a render makes the rest
/// for itself.
#[derive(Default)]
struct RuleLists {
    kept: Vec<RuleList>,
    next: usize,
    /// Whether a list (or what the rule's passes write to) that couldn't be made has been said.
    told: bool,
    /// The most words a list has held.
    largest: usize,
}

impl RuleLists {
    /// A render begins: each list is free for its work again, as many kept as are to be.
    fn begin(&mut self) {
        self.kept.truncate(RULE_LISTS_KEPT);
        self.next = 0;
    }
}

/// A list of the rule's tiles kept (see [`RuleLists`]), and its bind group with what it binds.
struct RuleList {
    buffer: wgpu::Buffer,
    bind: Option<(RuleBinds, wgpu::BindGroup)>,
}

/// What a rule pass's bind group binds besides its list (made again when any of it changes): the
/// uniforms, the frame's stamps, the stroke as it stands and where the part goes.
#[derive(Clone, PartialEq)]
struct RuleBinds {
    uniforms: wgpu::Buffer,
    stamps: wgpu::Buffer,
    target: wgpu::TextureView,
    out: wgpu::Buffer,
}

/// The most lists of the rule's tiles kept between renders (see [`RuleLists`]).
const RULE_LISTS_KEPT: usize = 8;

/// The most words a list of the rule's tiles holds (8 MB): a part of the canvas whose list would
/// hold more is laid in smaller parts (see [`rule_lists`]). A sample stroke of thousands of big
/// stamps took hundreds of MB in one, past what a phone could make.
const RULE_LIST_MOST: usize = 1 << 21;

/// The fewest bytes a list of the rule's tiles is made with.
const RULE_LIST_LEAST: u64 = 64 << 10;

/// A buffer for a list of the rule's tiles, `size` bytes.
fn rule_list_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    #[cfg(test)]
    let size = if tests::fails("stamp rule tiles") { device.limits().max_buffer_size.saturating_add(4) } else { size };
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("stamp rule tiles"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// The lists of the rule's tiles (see [`rule_tiles`]) for part `rect` of the canvas, each with
/// the part it is for: as many as it takes for none to hold more than `most` words, a part whose
/// list would be cut in four on its tiles' edges. Every stamp over a pixel is in its part's list,
/// so a pixel comes out the same however its part is cut.
fn rule_lists(instances: &[StampInstance], first: u32, rect: IRect, rule: u32, most: usize) -> Vec<(IRect, Vec<u32>)> {
    let mut lists = Vec::new();
    let mut todo = vec![rect];
    while let Some(r) = todo.pop() {
        let Some(list) = rule_tiles(instances, first, r, rule) else { continue };
        let (wide, tall) = (r.width() > RULE_TILE, r.height() > RULE_TILE);
        if list.len() <= most || !(wide || tall) {
            lists.push((r, list));
            continue;
        }
        let half = |from: i32, n: u32| from + i32::try_from((n / 2).div_ceil(RULE_TILE) * RULE_TILE).unwrap_or(0);
        let mx = if wide { half(r.x0, r.width()) } else { r.x1 };
        let my = if tall { half(r.y0, r.height()) } else { r.y1 };
        let quarters = [
            IRect::new(mx, my, r.x1, r.y1),
            IRect::new(r.x0, my, mx, r.y1),
            IRect::new(mx, r.y0, r.x1, my),
            IRect::new(r.x0, r.y0, mx, my),
        ];
        todo.extend(quarters.into_iter().filter(|q| !q.is_empty()));
    }
    lists
}

/// What the rule shader is given for a part `part` of the canvas: its corner, tiles across and
/// the rule, then each tile's first stamp and count in the list after the table, then the list:
/// the stamps (as their places among the frame's, `first` on) whose quads reach each tile, in
/// order. None if none reach the part.
fn rule_tiles(instances: &[StampInstance], first: u32, part: IRect, rule: u32) -> Option<Vec<u32>> {
    let (across, down) = (part.width().div_ceil(RULE_TILE), part.height().div_ceil(RULE_TILE));
    let tiles = (across * down) as usize;
    if tiles == 0 {
        return None;
    }
    let tile = |v: i32, from: i32| (v - from).max(0) as u32 / RULE_TILE;
    // each stamp's tiles: first and last across and down
    let reaches: Vec<Option<[u32; 4]>> = instances
        .iter()
        .map(|s| {
            let b = quad_reach(s).intersect(part);
            let finite = s.radius.is_finite() && s.center.iter().all(|v| v.is_finite());
            (finite && !b.is_empty()).then(|| {
                let [x0, y0] = [tile(b.x0, part.x0), tile(b.y0, part.y0)];
                [x0, y0, tile(b.x1 - 1, part.x0).min(across - 1), tile(b.y1 - 1, part.y0).min(down - 1)]
            })
        })
        .collect();
    let mut counts = vec![0u32; tiles];
    for &[x0, y0, x1, y1] in reaches.iter().flatten() {
        for y in y0..=y1 {
            for x in x0..=x1 {
                if let Some(c) = counts.get_mut((y * across + x) as usize) {
                    *c += 1;
                }
            }
        }
    }
    let listed: u32 = counts.iter().sum();
    if listed == 0 {
        return None;
    }
    let head = 4 + 2 * tiles as u32;
    let mut out = Vec::with_capacity((head + listed) as usize);
    out.extend_from_slice(&[part.x0 as u32, part.y0 as u32, across, rule]);
    // each tile's first place in the list, and how many
    let mut next = vec![0u32; tiles];
    let mut at = head;
    for (i, &c) in counts.iter().enumerate() {
        out.extend_from_slice(&[at, c]);
        if let Some(n) = next.get_mut(i) {
            *n = at;
        }
        at += c;
    }
    out.resize((head + listed) as usize, 0);
    for (k, r) in reaches.iter().enumerate() {
        let Some([x0, y0, x1, y1]) = *r else { continue };
        for y in y0..=y1 {
            for x in x0..=x1 {
                let Some(n) = next.get_mut((y * across + x) as usize) else { continue };
                if let Some(slot) = out.get_mut(*n as usize) {
                    *slot = first + k as u32;
                }
                *n += 1;
            }
        }
    }
    Some(out)
}

/// How far past its size a round tip of radius `r` reaches, by its hardness: (scale, growth) for
/// its drawn radius, scale·r + growth. Measured for a hard tip (0.95: a stroke of diameter d is
/// 0.971·d + 1.87 px across) and a medium hard one (0.75: 1.043·d + 1.44 px), whose soft rim
/// builds up past the size along a stroke; between them in between, and no further either way.
/// Those were measured from 5 px across up. Below about 6 px a hard tip reaches less far, down to
/// 0.55 of it for the least tip: a shape so small is laid on a quad only 0.71 px past it, from
/// its coarsest image, so a thin line keeps close to its size (a medium hard tip's softer rim
/// already does).
fn round_tip_reach(hardness: f32, r: f32) -> (f32, f32) {
    let t = if hardness.is_finite() { ((hardness - 0.75) / 0.2).clamp(0.0, 1.0) } else { 1.0 };
    let small = 1.0 - t * (0.45 - 0.14 * r).max(0.0);
    (1.096 + (0.971 - 1.096) * t, (0.36 + (0.735 - 0.36) * t) * small)
}

/// The radius a stamp of `radius` is drawn at in `style`, thinned `taper` of the way by a taper
/// (the round tip's rim with it: measured, a taper narrows a thin brush and a wide one to the same
/// shares of their widths, so its reach goes by the stamp's size before the taper).
fn drawn_radius(style: &StrokeStyle, radius: f32, taper: f32) -> f32 {
    let r = radius.max(0.0);
    if style.shape.is_some() || r <= 0.0 {
        return r;
    }
    let taper = if taper.is_finite() { taper.clamp(0.0, 1.0) } else { 1.0 };
    let (scale, growth) = round_tip_reach(style.hardness, if taper > 0.0 { r / taper } else { r });
    r * scale + growth * taper
}

/// A stamp's moving grain's depth and tile size, its share of the secondary colour and its tilt
/// gradation, as its instance takes them: the tile size below 0 for a grain read mirrored.
fn stamp_look(s: &Stamp) -> [f32; 4] {
    let [depth, size, secondary, gradation] = [s.grain_depth, s.grain_size, s.secondary, s.gradation]
        .map(|v| if v.is_finite() { v.clamp(0.0, 4096.0) } else { 0.0 });
    let size = if s.grain_mirrored { -size.max(1e-3) } else { size };
    [depth, size, secondary, gradation]
}

/// A stamp's mirroring and colour shift for the GPU, kept finite.
/// A stamp's flips (each 1 or -1), and its tint as the shader takes it: the hue's turn, the
/// saturation's keep and add, the brightness's keep, then apart its add.
fn stamp_extras(s: &Stamp) -> ([f32; 2], [f32; 4], f32) {
    let flip = s.flip.map(|f| if f { -1.0 } else { 1.0 });
    let t = s.tint;
    let ok = |v: f32, none: f32| if v.is_finite() { v.clamp(-4.0, 4.0) } else { none };
    let [sk, sa] = t.saturation;
    let [bk, ba] = t.brightness;
    (flip, [ok(t.hue, 0.0), ok(sk, 1.0), ok(sa, 0.0), ok(bk, 1.0)], ok(ba, 0.0))
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct StampUniform {
    canvas_size: [f32; 2],
    hardness: f32,
    shape: i32,
    color: [f32; 4],
    grain: i32,
    grain_scale: f32,
    grain_depth: f32,
    grain_brightness: f32,
    grain_contrast: f32,
    grain_rotation: f32,
    /// How the grain combines with the shape (a blend mode's number).
    grain_blend: u32,
    /// 1 when the grain is read unfiltered (sharp).
    grain_sharp: u32,
    /// The secondary colour (straight sRGB), which stamps mix in as far as they say.
    secondary: [f32; 4],
    /// 1 when the shape is read unfiltered (sharp).
    shape_sharp: u32,
    /// The coarsest mip level the shape is read from.
    shape_lod_cap: f32,
    /// Pixels a side of the image a moving grain is read from.
    grain_side: f32,
    /// What its shapes are (see [`TipKind`]).
    tip_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LayerUniform {
    opacity: f32,
    stroke_mode: u32,
    stroke_opacity: f32,
    blend: u32,
    clipped: u32,
    grain: i32,
    grain_scale: f32,
    grain_depth: f32,
    solid: [f32; 4],
    wet: f32,
    burnt: f32,
    threshold: f32,
    grain_brightness: f32,
    grain_contrast: f32,
    /// 1 when the layer shows through its mask, and when the stroke being drawn is on the mask.
    masked: f32,
    stroke_on_mask: f32,
    /// How the stroke blends into the layer (a blend mode's number).
    stroke_blend: u32,
    /// An onion skin's colour, screened over the layer, and how much (none at 0).
    tint: [f32; 4],
    /// The stroke's texturized grain turned, radians, and how it and the burnt edges combine
    /// with the stroke (blend modes' numbers).
    grain_rotation: f32,
    grain_blend: u32,
    burnt_blend: u32,
    /// 1 when the grain is read unfiltered (sharp).
    grain_sharp: f32,
    /// A dual brush's second stroke: how its coverage combines with the first's (a blend mode's
    /// number + 1, with [`DUAL_CLASSIC`]; 0: no second), and where it is cut first (0..1;
    /// negative: not cut).
    dual: u32,
    dual_threshold: f32,
    /// 1 when the clip base shows through its own mask, which clipping then follows.
    clip_masked: f32,
    /// Pixels a side of the image the grain is read from.
    grain_side: f32,
    /// How many of this canvas's pixels a pixel of the canvas strokes are given in takes, and
    /// where its top left is in those (see [`Canvas::draw_scaled`]): what grain fixed to the
    /// canvas is read by.
    scaled: [f32; 4],
    /// The paper (see [`CanvasPaper`]): how strongly its hollows take the stroke's paint away (0:
    /// the stroke takes no paper), how many canvas pixels a pixel of its tile covers, and how deep
    /// it shows in the background (0: a flat colour).
    paper: [f32; 4],
    /// Where the grain fixed to the canvas starts, in tiles (x, y; the rest unused).
    grain_start: [f32; 4],
}

impl Default for LayerUniform {
    fn default() -> LayerUniform {
        LayerUniform {
            opacity: 1.0,
            stroke_mode: STROKE_NONE,
            stroke_opacity: 0.0,
            blend: 0,
            clipped: 0,
            grain: -1,
            grain_scale: 1.0,
            grain_depth: 0.0,
            solid: [0.0; 4],
            wet: 0.0,
            burnt: 0.0,
            threshold: -1.0,
            grain_brightness: 0.0,
            grain_contrast: 0.0,
            masked: 0.0,
            stroke_on_mask: 0.0,
            stroke_blend: 0,
            tint: [0.0; 4],
            grain_rotation: 0.0,
            grain_blend: MULTIPLY_MODE,
            burnt_blend: MULTIPLY_MODE,
            grain_sharp: 0.0,
            dual: 0,
            dual_threshold: -1.0,
            clip_masked: 0.0,
            grain_side: TEXTURE_SIZE as f32,
            scaled: [1.0, 0.0, 0.0, 0.0],
            paper: [0.0, 1.0, 0.0, 0.0],
            grain_start: [0.0; 4],
        }
    }
}

/// How a layer shows besides its own settings: Animation Assist's onion skins.
#[derive(Clone, Copy)]
struct Look {
    tint: [f32; 4],
    opacity: f32,
}

impl Look {
    const PLAIN: Look = Look { tint: [0.0; 4], opacity: 1.0 };
}

impl LayerUniform {
    /// With the stroke's second, if it has one (a dual brush's).
    fn with_dual(self, stroke: Option<&ActiveStroke>) -> LayerUniform {
        match stroke.and_then(|s| s.second) {
            Some(d) => LayerUniform { dual: d.uniform_mode(), dual_threshold: d.threshold, ..self },
            None => self,
        }
    }

    /// With a fill shown over what is selected, if there is one: into the layer, or into its
    /// mask when that is `fill`'s layer.
    fn with_fill(self, fill: Option<FillPreview>, mask: Option<LayerId>) -> LayerUniform {
        let Some(f) = fill else { return self };
        let [r, g, b] = f.colour.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 });
        LayerUniform {
            stroke_mode: if f.alpha_lock { STROKE_FILL_LOCKED } else { STROKE_FILL },
            stroke_opacity: 1.0,
            stroke_on_mask: if Some(f.layer) == mask { 1.0 } else { 0.0 },
            solid: [r, g, b, 1.0],
            ..self
        }
    }

    /// With the paper `paper` ([`Canvas::paper_look`]) the stroke, if there is one, takes.
    fn with_paper(self, stroke: bool, paper: [f32; 4]) -> LayerUniform {
        if stroke { LayerUniform { paper, ..self } } else { self }
    }

    /// With the stroke's look: its canvas grain, if it has one, and its edges and threshold.
    fn with_grain(self, style: Option<&StrokeStyle>) -> LayerUniform {
        let Some(s) = style else { return self };
        let look = LayerUniform {
            wet: if s.preview && !s.sample { -s.wet_edges } else { s.wet_edges },
            burnt: if s.preview { 0.0 } else { s.burnt_edges },
            threshold: s.alpha_threshold,
            grain_brightness: s.grain_brightness,
            grain_contrast: s.grain_contrast,
            stroke_blend: s.blend | if s.luminance { STROKE_LUMINANCE } else { 0 },
            grain_rotation: s.grain_rotation,
            grain_blend: s.grain_blend,
            burnt_blend: s.burnt_blend,
            grain_sharp: if s.grain_sharp { 1.0 } else { 0.0 },
            grain_side: s.grain_side,
            ..self
        };
        match s.canvas_grain() {
            Some((g, scale, depth)) => {
                let start = s.grain_start.map(|t| if t.is_finite() { t.rem_euclid(1.0) } else { 0.0 });
                let grain_start = [start[0], start[1], 0.0, 0.0];
                LayerUniform { grain: g as i32, grain_scale: scale, grain_depth: depth, grain_start, ..look }
            }
            None => look,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct DisplayUniform {
    m0: [f32; 4],
    m1: [f32; 4],
    /// A colour matrix's rows (linear light), the first's last number 1 to apply it.
    c0: [f32; 4],
    c1: [f32; 4],
    c2: [f32; 4],
    /// How far the quad reaches past the canvas's sides (its 0..1 across and down), then 1 to
    /// smooth the edge over that; all 0 for a quad drawn exactly.
    edge: [f32; 4],
    /// The look's rows (see [`Target::look`]), applied while `m1`'s last number is 1.
    look: [[f32; 4]; 3],
}

impl DisplayUniform {
    /// Showing the canvas through `look`, if there is one.
    fn looking(mut self, look: Option<ViewLook>) -> DisplayUniform {
        if let Some(look) = look {
            self.look = look;
            self.m1[3] = 1.0;
        }
        self
    }

    /// The map `m` and target encoding `srgb`, colours moved by `convert` if there is one, or by
    /// the bound table if `lut`.
    fn new(m0: [f32; 4], m1: [f32; 4], convert: Option<[[f32; 3]; 3]>, lut: bool) -> DisplayUniform {
        let row = |r: [f32; 3], on: f32| [r[0], r[1], r[2], on];
        let table = if lut { 1.0 } else { 0.0 };
        match convert.filter(|_| !lut) {
            Some([r0, r1, r2]) => DisplayUniform {
                m0,
                m1,
                c0: row(r0, 1.0),
                c1: row(r1, 0.0),
                c2: row(r2, 0.0),
                edge: [0.0; 4],
                look: [[0.0; 4]; 3],
            },
            None => DisplayUniform {
                m0,
                m1,
                c0: [0.0; 4],
                c1: [0.0, 0.0, 0.0, table],
                c2: [0.0; 4],
                edge: [0.0; 4],
                look: [[0.0; 4]; 3],
            },
        }
    }

    /// With the canvas's edge smoothed, for the map `m` (the unit square to clip space) onto a
    /// target `size` pixels: the quad reaches a target pixel past each side, and each pixel along
    /// the edge shows as much of the canvas as covers it, not all or none (steps along a turned
    /// canvas's sides).
    fn smoothed(mut self, m: &Affine, size: (f32, f32)) -> DisplayUniform {
        let across = (m.a * size.0 / 2.0).hypot(m.b * size.1 / 2.0);
        let down = (m.c * size.0 / 2.0).hypot(m.d * size.1 / 2.0);
        if across.is_finite() && down.is_finite() && across > 0.0 && down > 0.0 {
            self.edge = [1.0 / across, 1.0 / down, 1.0, 0.0];
        }
        self
    }
}

/// The most points a veil's hole has (see [`Canvas::veil_hole`]).
pub const VEIL_POINTS: usize = 64;

/// The veil is drawn a cell at a time, this many across and down its rectangle: only the cells
/// the hole's edge passes near test their pixels against the hole; the rest are wholly veiled,
/// or wholly in the hole and not drawn (see [`VeilCells`]).
pub const VEIL_GRID: usize = 64;
/// The words the cells' kinds take, two bits a cell.
const VEIL_CELL_WORDS: usize = VEIL_GRID * VEIL_GRID / 16;

/// What the veil's shader is told: its rectangle on the canvas (left, top, width, height), the
/// colour round the canvas as the target takes it and how many points the hole has, the hole's
/// outline (two points an entry), canvas pixels, and how each cell is drawn ([`VeilCells`]).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct VeilUniform {
    rect: [f32; 4],
    surround: [f32; 4],
    points: [[f32; 4]; VEIL_POINTS / 2],
    cells: [[u32; 4]; VEIL_CELL_WORDS / 4],
}

/// How one of a veil's cells is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VeilCell {
    /// Wholly in the hole: not drawn.
    Open = 0,
    /// Wholly veiled: drawn without looking at the hole.
    Veiled = 1,
    /// The hole's edge passes through it or near it: each pixel tested against the hole.
    Edge = 2,
}

/// How each of a veil's [`VEIL_GRID`] x [`VEIL_GRID`] cells is drawn, row by row, two bits a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VeilCells([u32; VEIL_CELL_WORDS]);

impl VeilCells {
    /// The cells of a veil over `rect` (canvas pixels) with a hole outlined by `hole` (canvas
    /// pixels; fewer than three points: no hole) whose edge is smoothed over `margin` canvas
    /// pixels each way: a cell within `margin` of the outline is an edge cell; every other is
    /// wholly in the hole or out of it, as its middle is (by the crossings to its right, as the
    /// shader tells inside from outside).
    pub fn of(rect: IRect, hole: &[[f32; 2]], margin: f32) -> VeilCells {
        let mut cells = VeilCells([0; VEIL_CELL_WORDS]);
        let points = hole.get(..hole.len().min(VEIL_POINTS)).unwrap_or_default();
        let g = VEIL_GRID;
        let (x, y) = (rect.x0 as f32, rect.y0 as f32);
        let (cw, ch) = (rect.width() as f32 / g as f32, rect.height() as f32 / g as f32);
        if points.len() < 3 || cw <= 0.0 || ch <= 0.0 {
            for i in 0..g * g {
                cells.set(i, VeilCell::Veiled);
            }
            return cells;
        }
        let margin = if margin.is_nan() { f32::MAX } else { margin.max(0.0) };
        let n = points.len();
        let segment = |k: usize| (points.get(k).copied(), points.get((k + 1) % n).copied());
        // the cells each piece of the outline passes within the margin of
        let mut edge = vec![false; g * g];
        // the cells from `lo` to `hi` along one side, any of them on the veil
        let span = |lo: f32, hi: f32, origin: f32, side: f32| {
            let (a, b) = (((lo - origin) / side).floor(), ((hi - origin) / side).floor());
            (b >= 0.0 && a < g as f32).then(|| (a.max(0.0) as usize)..=(b.min(g as f32 - 1.0) as usize))
        };
        for k in 0..n {
            let (Some(a), Some(b)) = segment(k) else { continue };
            let across = span(a[0].min(b[0]) - margin, a[0].max(b[0]) + margin, x, cw);
            let down = span(a[1].min(b[1]) - margin, a[1].max(b[1]) + margin, y, ch);
            let (Some(across), Some(down)) = (across, down) else { continue };
            for cy in down {
                for cx in across.clone() {
                    let i = cy * g + cx;
                    if edge.get(i) == Some(&false) {
                        let grown = [
                            x + cx as f32 * cw - margin,
                            y + cy as f32 * ch - margin,
                            x + (cx + 1) as f32 * cw + margin,
                            y + (cy + 1) as f32 * ch + margin,
                        ];
                        if let Some(e) = edge.get_mut(i) {
                            *e = segment_meets_box(a, b, grown);
                        }
                    }
                }
            }
        }
        // the rest by where the outline crosses the middle of each row of cells
        let mut crossings: Vec<f32> = Vec::with_capacity(n);
        for cy in 0..g {
            let py = y + (cy as f32 + 0.5) * ch;
            crossings.clear();
            for k in 0..n {
                let (Some(a), Some(b)) = segment(k) else { continue };
                if (a[1] > py) != (b[1] > py) {
                    crossings.push(a[0] + (py - a[1]) / (b[1] - a[1]) * (b[0] - a[0]));
                }
            }
            for cx in 0..g {
                let i = cy * g + cx;
                let kind = if edge.get(i) == Some(&true) {
                    VeilCell::Edge
                } else {
                    let px = x + (cx as f32 + 0.5) * cw;
                    let right = crossings.iter().filter(|&&c| px < c).count();
                    if right % 2 == 1 { VeilCell::Open } else { VeilCell::Veiled }
                };
                cells.set(i, kind);
            }
        }
        cells
    }

    fn set(&mut self, i: usize, kind: VeilCell) {
        if let Some(word) = self.0.get_mut(i / 16) {
            let shift = (i % 16) * 2;
            *word = (*word & !(3 << shift)) | ((kind as u32) << shift);
        }
    }

    /// How cell (`x`, `y`) is drawn (counted from the rectangle's top left).
    pub fn get(&self, x: usize, y: usize) -> VeilCell {
        let i = y * VEIL_GRID + x;
        match self.0.get(i / 16).map_or(1, |w| (w >> ((i % 16) * 2)) & 3) {
            0 => VeilCell::Open,
            2 => VeilCell::Edge,
            _ => VeilCell::Veiled,
        }
    }

    /// The share of the cells (so of the veil's pixels) that are `kind`.
    pub fn share(&self, kind: VeilCell) -> f32 {
        let n =
            (0..VEIL_GRID).flat_map(|y| (0..VEIL_GRID).map(move |x| (x, y))).filter(|&(x, y)| self.get(x, y) == kind);
        n.count() as f32 / (VEIL_GRID * VEIL_GRID) as f32
    }

    /// As the shader reads them: four words an entry.
    fn packed(&self) -> [[u32; 4]; VEIL_CELL_WORDS / 4] {
        let mut out = [[0; 4]; VEIL_CELL_WORDS / 4];
        for (entry, words) in out.iter_mut().zip(self.0.as_chunks::<4>().0) {
            *entry = *words;
        }
        out
    }
}

/// Whether the segment from `a` to `b` meets the box (left, top, right, bottom).
fn segment_meets_box(a: [f32; 2], b: [f32; 2], r: [f32; 4]) -> bool {
    let [x0, y0, x1, y1] = r;
    if a[0].max(b[0]) < x0 || a[0].min(b[0]) > x1 || a[1].max(b[1]) < y0 || a[1].min(b[1]) > y1 {
        return false;
    }
    // the box's corners all on one side of the line: it passes by
    let side = |x: f32, y: f32| (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0]);
    let s = [side(x0, y0), side(x1, y0), side(x0, y1), side(x1, y1)];
    !(s.iter().all(|v| *v > 0.0) || s.iter().all(|v| *v < 0.0))
}

/// Part of the composite as it was before a change, drawn over the canvas but for a hole that
/// grows: the change shown spreading in from a point (see [`Canvas::veil_begin`]).
struct Veil {
    rect: IRect,
    /// Its picture, as it is shown smoothed or crisp (see [`Target::crisp_from`]).
    _texture: wgpu::Texture,
    bind: wgpu::BindGroup,
    crisp: wgpu::BindGroup,
    uniform: wgpu::Buffer,
    uniform_bind: wgpu::BindGroup,
    /// The hole this frame, canvas pixels.
    hole: Vec<[f32; 2]>,
}

/// Part of the canvas drawn again at the target's resolution, shown over it in its place (see
/// [`Canvas::set_sharp`]).
struct Sharp {
    /// Where on the canvas: left, top, width, height (canvas pixels, fractions allowed).
    rect: [f32; 4],
    _texture: wgpu::Texture,
    bind: wgpu::BindGroup,
}

/// What the screen shows while the layers but the current one are dimmed (see
/// [`Canvas::set_dim_others`]): the composite faded toward the background, the current layer
/// drawn over that as it is. Made only while they are; the composite itself, which everything read
/// from the canvas reads, stays as it is.
struct Trace {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// It as shown, smoothed or crisp, as the composite's are.
    display_bind: wgpu::BindGroup,
    crisp_bind: wgpu::BindGroup,
    /// The dim and the layer it was drawn for, whole: drawn whole again when either changes.
    shows: Option<(f32, LayerId)>,
}

impl Trace {
    fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, width: u32, height: u32) -> Trace {
        let texture = texture(device, "trace", width, height, LAYER_FORMAT);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = |label: &str, mag_filter: wgpu::FilterMode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                mag_filter,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        };
        let display_bind = sampled_bind(device, layout, &view, &sampler("trace", wgpu::FilterMode::Linear));
        let crisp_bind = sampled_bind(device, layout, &view, &sampler("trace crisp", wgpu::FilterMode::Nearest));
        Trace { texture, view, display_bind, crisp_bind, shows: None }
    }
}

/// An encoded colour moved by a linear-light matrix (clipped), as the display shader does.
fn convert_colour(c: [f32; 3], m: Option<[[f32; 3]; 3]>) -> [f32; 3] {
    let Some(m) = m else { return c };
    use procraft_engine::profile::{apply, decode, encode};
    apply(m, c.map(decode)).map(|v| encode(v.clamp(0.0, 1.0)))
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct BackdropUniform {
    v0: [f32; 4],
    v1: [f32; 4],
    v2: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct TransformUniform {
    r0: [f32; 4],
    r1: [f32; 4],
    r2: [f32; 4],
    p: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SurroundUniform {
    v0: [f32; 4],
    v1: [f32; 4],
    v2: [f32; 4],
}

/// Where the surround picture lies (target pixels), the surround's colour (sRGB) and whether the
/// target encodes sRGB itself.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PictureUniform {
    v0: [f32; 4],
    v1: [f32; 4],
}

const STROKE_NONE: u32 = 0;
const STROKE_PAINT: u32 = 1;
const STROKE_ERASE: u32 = 2;
const STROKE_PAINT_LOCKED: u32 = 3;
const STROKE_LAID: u32 = 4;
/// As `STROKE_LAID`, in a stroke of 8 bits a channel: its alpha marked within it (see the shader).
const STROKE_LAID_HALVED: u32 = 5;
/// A colour filling what is selected (the selection bound as the stroke, the colour as `solid`):
/// over the layer, or with its alpha kept (see [`FillPreview`]).
const STROKE_FILL: u32 = 6;
const STROKE_FILL_LOCKED: u32 = 7;

/// How a paint layer is clipped as it composites (a layer uniform's `clipped`): not at all;
/// through the alpha of the base it is clipped to, drawn without that base (shown alone, or the
/// base not shown); in its clipping group, onto the base (the backdrop) as if that were opaque,
/// shown as much as the base is; or as that group's base, written as it is.
const CLIP_NONE: u32 = 0;
const CLIP_BY_BASE: u32 = 1;
const CLIP_ATOP: u32 = 2;
const CLIP_BASE: u32 = 3;

/// A new brush's smudge pull (see [`StrokeStyle::pull`]).
const NEW_SMUDGE_PULL: f32 = 0.75;
/// A brush's pull (wet paint's or the smudge's) to this power is how much of what it carries the
/// brush keeps at each stamp.
const PULL_POWER: f32 = 0.125;
/// A number in 0..1 that looks random, from `n`.
fn unit_hash(n: u32) -> f32 {
    let mut x = n.wrapping_mul(0x9e37_79b9) ^ 0x85eb_ca6b;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2c1b_3c6d);
    x ^= x >> 12;
    (x & 0xffff) as f32 / 65535.0
}

/// What a smudge brush carries: a grid fixed to the canvas's axes, this many cells on a side, a
/// canvas pixel a cell unless the stroke's first stamp is wider than it (see the shader).
const SMUDGE_GRID: u32 = 256;
/// The most cells a stamp reaches from the grid's middle.
const SMUDGE_REACH: i32 = SMUDGE_GRID as i32 / 2 - 1;
const SMUDGE_UNIFORM_SIZE: u64 = std::mem::size_of::<SmudgeUniform>() as u64;

/// A wet stamp's (mixture, pull) once the stroke has gone `length` canvas pixels: the fresh paint
/// it mixes into what it carries is its charge (running out by the cube root of the length) and
/// what its dilution leaves ((1 - dilution)^2.4, as far as the fall off has not run it out), at
/// least its attack (the stamp's `attack` share of it: its pressure), times `jitter`; the pull is
/// how much of what it carries the brush keeps at each stamp (the brush's pull to the power 1/8).
/// The stamp's pressure scales the dilution and the charge by `dilution_by` and `charge_by` (their
/// curves).
fn wet_mixture(
    style: &StrokeStyle,
    length: f32,
    jitter: f32,
    attack: f32,
    dilution_by: f32,
    charge_by: f32,
) -> (f32, f32) {
    let charge = if style.load > 0.0 { 1.0 - run_out(1.0 - style.load, length) } else { 0.0 } * charge_by;
    let diluted =
        (1.0 - run_out(style.falloff, length)) * (1.0 - style.dilution.clamp(0.0, 1.0) * dilution_by).powf(2.4);
    let attack = style.attack.clamp(0.0, 1.0) * attack.clamp(0.0, 1.0);
    let mixture = ((charge + diluted).max(attack) * jitter).clamp(0.0, 1.0);
    (mixture, style.wet_pull.unwrap_or(0.0).clamp(0.0, 1.0).powf(PULL_POWER))
}

/// How much of what a wet stamp carries it lays over what was under its pass's first stamp: all
/// of it when it neither picks up nor mixes (a plain smudge), its mixture on the stroke's first
/// pass, else its mixture ramping up through the pass (stamp `k` of `n`) from the grade's share.
fn final_mixture(mixture: f32, pull: f32, grade: f32, (k, n): (usize, usize), first: bool) -> f32 {
    if pull * mixture <= 0.0 {
        1.0
    } else if first || n == 0 {
        mixture
    } else {
        (mixture * (grade + (1.0 - grade) * k as f32 / n as f32)).clamp(0.0, 1.0)
    }
}

/// Where a stamp comes in its stroke: when its input came (ms), how far along the path it is
/// (canvas pixels), and which of a symmetry's copies of the stroke it is on (see
/// [`Stamp::copy`]).
#[derive(Clone, Copy)]
struct Paced {
    time_ms: f64,
    distance: f32,
    copy: usize,
}

/// The pass wet paint input at `time_ms` is laid in: a display frame's input a pass, or (a brush's
/// preview, its stroke drawn all at once) each input sample's stamps a pass of their own.
fn wet_pass(time_ms: f64, preview: bool) -> i64 {
    if preview {
        return (time_ms * 1024.0).round() as i64;
    }
    (time_ms / WET_FRAME_MS).floor() as i64
}

/// The colour `c` tinted (see [`stamp_extras`]), as the stamp shader does it.
fn tinted(c: [f32; 3], [turn, keep_s, add_s, keep_b]: [f32; 4], add_b: f32) -> [f32; 3] {
    if [turn, keep_s, add_s, keep_b, add_b] == [0.0, 1.0, 0.0, 1.0, 0.0] {
        return c;
    }
    let [r, g, b] = c;
    let high = r.max(g).max(b);
    let range = high - r.min(g).min(b);
    let (hue, saturation) = if range <= 1e-5 {
        (0.0, 0.0)
    } else if high == r {
        ((g - b) / range, range / high)
    } else if high == g {
        ((b - r) / range + 2.0, range / high)
    } else {
        ((r - g) / range + 4.0, range / high)
    };
    let hue = (hue / 6.0 + turn).rem_euclid(1.0);
    let saturation = (saturation * keep_s + add_s).clamp(0.0, 1.0);
    let brightness = (high * keep_b + add_b).clamp(0.0, 1.0);
    [5.0, 3.0, 1.0].map(|n: f32| {
        let k = (hue + n / 6.0).rem_euclid(1.0) * 6.0;
        brightness - brightness * saturation * k.min(4.0 - k).clamp(0.0, 1.0)
    })
}

/// What the stamp `s` paints with: the stroke's colour as it tints it, mixed towards the secondary
/// colour as far as it says.
fn stamp_paint(s: &StampInstance, style: &StrokeStyle) -> [f32; 3] {
    let [r, g, b] = tinted(style.color, s.tint, s.brightness_add);
    let [other_r, other_g, other_b] = style.secondary;
    let towards = |from: f32, to: f32| from + (to - from) * s.look[2];
    [towards(r, other_r), towards(g, other_g), towards(b, other_b)]
}

/// A smudge stamp's uniform: what every pass reads of the stamp `s` and the stroke's `style`
/// (the rest as the pass sets it).
fn smudge_uniform(s: &StampInstance, style: &StrokeStyle, bbox: IRect, (width, height): (u32, u32)) -> SmudgeUniform {
    let moving = style.grain_mode == GrainMode::Moving;
    SmudgeUniform {
        center: s.center,
        radius: s.radius.max(0.5),
        angle: s.angle,
        roundness: s.roundness,
        alpha: (s.alpha * style.opacity).clamp(0.0, 1.0),
        pull: 1.0,
        hardness: style.hardness.clamp(0.0, 1.0),
        // each stamp its own of a set of shapes (see `Stamp::tip`)
        shape: style.shape.map_or(-1, |shape| shape as i32 + s.tip as i32),
        tip_kind: style.tip_kind as u32,
        paint_rate: 0.0,
        pick: s.center,
        dull: 0.0,
        dull_weighted: 0,
        smear_over: 0,
        passed: 0,
        pass_origin: [0; 2],
        source_image: u32::from(style.from_image),
        warp_kind: 0,
        warp_shift: [0.0; 2],
        warp_amount: 0.0,
        sharpen: 0.0,
        kept: -1,
        preserve_alpha: u32::from(style.preserve_alpha),
        // the window's, filled in where it is laid
        stride: 0,
        bbox: [bbox.x0, bbox.y0, bbox.x1, bbox.y1],
        size: [width, height],
        grid: SMUDGE_GRID,
        rule: wet_rule(style),
        paint: [style.color[0], style.color[1], style.color[2], 1.0],
        mode: 0,
        transfer: if s.more[2].is_finite() { s.more[2].clamp(0.0, 1.0) } else { 1.0 },
        final_mixture: 1.0,
        grade: style.grade,
        blur: 0.0,
        grain: style.grain.map_or(-1, |g| g as i32),
        // a moving grain sized and as deep as this stamp says
        grain_scale: if moving { -(style.grain_scale * s.look[1].abs()).max(1.0) } else { style.grain_scale },
        grain_depth: if moving { (style.grain_depth * s.look[0]).clamp(0.0, 1.0) } else { style.grain_depth },
        // only the patch turns by the stamp's own turn, where it is read from staying put: the
        // wet shader turns all it reads, so that is turned back first
        grain_offset: {
            let (sin, cos) = s.grain_turn.sin_cos();
            let [x, y] = s.grain_offset;
            [x * cos + y * sin, y * cos - x * sin]
        },
        grain_rotation: style.grain_rotation + s.grain_turn,
        grain_sharp: if style.grain_sharp { 1.0 } else { 0.0 },
        shape_sharp: if style.shape_sharp { 1.0 } else { 0.0 },
        shape_lod_cap: style.shape_lod_cap,
        grain_press: s.more[0],
        grain_bleed: s.more[1],
        grain_once: 0.0,
        anchor: s.center,
        scale: 1.0,
        half: 1,
        count: 0,
        plot: 0,
        index: 0,
        carried: 0,
        modulated: 0,
        grain_blend: style.grain_blend,
        dual: 0,
        dual_threshold: -1.0,
        laid_apart: 0,
        source_before: u32::from(style.wet_from_before),
        grain_brightness: style.grain_brightness,
        grain_contrast: style.grain_contrast,
        wet_edges: if style.preview { 0.0 } else { style.wet_edges },
        luminance: match (style.luminance && style.wet_pull.is_some(), style.wet_from_before) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        },
        grain_side: style.grain_side,
        burnt: if style.preview { 0.0 } else { style.burnt_edges },
        burnt_blend: style.burnt_blend,
        flip: s.flip,
        rows: 0,
        origin: [0, 0],
        part: smudge::WHOLE,
        run: [0; 4],
        grain_mirrored: u32::from(moving && s.look[1] < 0.0),
        dither: 0,
        room: [0; 2],
    }
}

/// What a stamp laid in place rounds its paint to 8 bits by (see the shader's `deposit`): the
/// how-many-th stamp of its copy of the stroke it is (`count`, from 1), the same for each of a
/// symmetry's copies of a stamp, so that their pixels round alike.
fn dither_key(count: u32) -> u32 {
    count.wrapping_mul(0x9e37_79b9)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SmudgeUniform {
    center: [f32; 2],
    radius: f32,
    angle: f32,
    roundness: f32,
    alpha: f32,
    pull: f32,
    hardness: f32,
    shape: i32,
    /// The cells carried over from the stamp before (those within this many of the middle; -1
    /// at the stroke's first stamp).
    kept: i32,
    preserve_alpha: u32,
    /// u32 words a row of the buffers of the window the pass works in (see `smudge.rs`).
    stride: u32,
    bbox: [i32; 4],
    size: [u32; 2],
    grid: u32,
    /// How much of wet paint shows at a pixel, by its glaze (see [`wet_rule`]).
    rule: u32,
    /// Wet mix: the paint (straight sRGB), how much of it the brush mixes into what it carries at
    /// this stamp, and how much of what it carries it lays down.
    paint: [f32; 4],
    /// 0 smudges; 1 paints wet.
    mode: u32,
    /// What light pressure lets the stamp through to, for wet paint building up towards it.
    transfer: f32,
    final_mixture: f32,
    grade: f32,
    blur: f32,
    /// The grain: a layer (-1 for none), a tile's size in pixels (negative when it moves with the
    /// stamp) and its depth.
    grain: i32,
    grain_scale: f32,
    grain_depth: f32,
    /// Where a moving grain is read from at the stamp's middle (see `Stamp::grain_offset`), and
    /// the grain turned (radians), as the stamp shader takes them.
    grain_offset: [f32; 2],
    grain_rotation: f32,
    /// 1 when the grain is read unfiltered (sharp).
    grain_sharp: f32,
    /// 1 when the shape is read unfiltered (sharp).
    shape_sharp: f32,
    /// How hard the paint is pressed into a moving grain and how much that counts (see
    /// `Stamp::grain_press`).
    grain_press: f32,
    grain_bleed: f32,
    /// 1 when the texturized grain is laid over the wet stroke once (see `grain_once`).
    grain_once: f32,
    /// Where the grid's middle cell is (a whole pixel when a cell is one), canvas pixels a cell,
    /// and the cells this stamp reaches from the middle.
    anchor: [f32; 2],
    scale: f32,
    half: i32,
    /// Wet paint (see `cs_wet_plots`): the stamps in the pass, their plots' texels a side, this
    /// stamp's place in the pass, and the texels a side of the plot the pass starts from.
    count: u32,
    plot: u32,
    index: u32,
    carried: u32,
    /// 1 when wet paint builds up by what is left at each pixel (the modulated mode).
    modulated: u32,
    /// How the moving grain combines with the shape (a blend mode), for paint laid in place.
    grain_blend: u32,
    /// A dual brush's paint laid in place (see `cs_synthesize`): its dual mode + 1 (0: none) and
    /// its second's threshold (negative: none).
    dual: u32,
    dual_threshold: f32,
    /// 1 when the stamp only adds to the paint laid so far, which `cs_synthesize` lays down; 2
    /// when it is wet paint, which keeps what it lays as well.
    laid_apart: u32,
    /// The coarsest mip level the shape is read from.
    shape_lod_cap: f32,
    /// 1 when wet paint mixes with the layer as it was before the stroke (a glaze).
    source_before: u32,
    /// The grain's levels, as the stamp shader takes them.
    grain_brightness: f32,
    grain_contrast: f32,
    /// How far paint laid in place pools, as `cs_synthesize` lays it.
    wet_edges: f32,
    /// Wet paint with luminance blending: 1 when its colours mix squared.
    luminance: u32,
    /// Pixels a side of the image the grain is read from.
    grain_side: f32,
    /// How far paint laid apart burns the paint it goes over, and by what blend mode.
    burnt: f32,
    burnt_blend: u32,
    /// −1 where the stamp's shape is mirrored on that axis, else 1.
    flip: [f32; 2],
    /// The window's rows, and the canvas pixel at its first word (with `stride`).
    rows: u32,
    origin: [i32; 2],
    /// The part of a dispatch's cells or plot texels it does (see the shader).
    part: u32,
    /// What its shapes are (see [`TipKind`]): pictures cover as far as they are opaque.
    tip_kind: u32,
    /// What the brush carries has this share of the paint mixed in (a stamp that picks up behind
    /// it: see `Stamp::pick_up`).
    paint_rate: f32,
    /// Where the grid's middle cell picks up from (the anchor, or the stroke's last stamp's).
    pick: [f32; 2],
    /// Above 0: what it carries made one colour, the average of the cells within this share of its
    /// reach of the middle; weighed by the stamp's shape (1) or not (0).
    dull: f32,
    dull_weighted: u32,
    /// 1: what it carries is laid over what is there (else in place of it, as far as it lays).
    smear_over: u32,
    /// 1: a smudge picks up from the layer as the last pass left it (see [`Canvas::lay_smudge`]),
    /// kept from canvas pixel `pass_origin` on; 0: from the layer as it is.
    passed: u32,
    pass_origin: [i32; 2],
    /// 1: it picks up from the image as last shown (see [`StrokeStyle::from_image`]).
    source_image: u32,
    /// What it picks up comes through a warp (see `procraft_engine::stroke::Warp`): its kind (0
    /// none; 16 added: the nearest pixel), its shift and its amount; and how much what it picks up
    /// is sharpened against its blur.
    warp_kind: u32,
    warp_shift: [f32; 2],
    warp_amount: f32,
    sharpen: f32,
    /// A run of a pass's stamps laid at once (see `cs_deposit_run`): its first and its end among
    /// them, as [`WetPass`] lists them (`bbox` then all of theirs).
    run: [u32; 4],
    /// 1 where a moving grain is read mirrored (see `Stamp::grain_mirrored`); which of its copy's
    /// stamps it is (see [`dither_key`]); and room for more.
    grain_mirrored: u32,
    dither: u32,
    room: [u32; 2],
}

const _: () = assert!(size_of::<SmudgeUniform>().is_multiple_of(16));

/// The coarsest mip level of our brush images (256 texels a side) a small stamp reads its shape
/// from: 8 texels a side, so that a thin tip keeps its strength.
const SHAPE_LOD_CAP: f32 = 5.0;

/// As [`SHAPE_LOD_CAP`], for classic filtering (a filtering setting of 1): 16 texels a side.
const SHAPE_LOD_CAP_CLASSIC: f32 = 4.0;

/// How far a stamp's quad reaches past the stamp each way (pixels): its shape fills all of it.
const QUAD_REACH: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Wet paint is laid a display frame's stamps at a time, the frames this long (ms).
const WET_FRAME_MS: f64 = 1000.0 / 60.0;
/// The most stamps one pass of wet paint takes (a frame with more is laid in several).
const WET_PASS_MOST: usize = 64;
/// A wet stamp's plot's most texels a side, and the texels the plots of one pass share between
/// them (a pass of many stamps takes smaller plots).
const WET_PLOT_MOST: u32 = 128;
const WET_PLOTS_TEXELS: u64 = 1024 * 1024;

/// The stamps of one pass of wet paint (see `cs_wet_plots`), each as [`wet_stamp`] lists it.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct WetPass {
    stamps: [[f32; WET_STAMP_FLOATS]; WET_PASS_MOST],
}

/// The floats a stamp of a pass takes (as the shader's `WetStamp`).
const WET_STAMP_FLOATS: usize = 32;

/// How a pass of wet paint lists its stamp `u` (laid with `pull`, `mixture` and `final_mixture`,
/// painting with `paint`): its middle, radius and turn; roundness and those three; what it paints
/// with (each as the plots read them); and what it lays by itself, as its own uniform has it (see
/// the shader's `Dab`): its alpha, transfer, grain turn and shape; its grain's tile size and depth,
/// press and bleed; where its moving grain is read from and its mirroring; its bounds (as integers);
/// and whether its moving grain is read mirrored (1 or 0) and its dither key (as bits), with room
/// for more.
fn wet_stamp(
    u: &SmudgeUniform,
    [pull, mixture, final_mixture]: [f32; 3],
    [r, g, b]: [f32; 3],
) -> [f32; WET_STAMP_FLOATS] {
    let int = |v: i32| f32::from_bits(v.cast_unsigned());
    let [x0, y0, x1, y1] = u.bbox;
    [
        u.center[0],
        u.center[1],
        u.radius,
        u.angle,
        u.roundness,
        pull,
        mixture,
        final_mixture,
        r,
        g,
        b,
        1.0,
        u.alpha,
        u.transfer,
        u.grain_rotation,
        u.shape as f32,
        u.grain_scale,
        u.grain_depth,
        u.grain_press,
        u.grain_bleed,
        u.grain_offset[0],
        u.grain_offset[1],
        u.flip[0],
        u.flip[1],
        int(x0),
        int(y0),
        int(x1),
        int(y1),
        if u.grain_mirrored != 0 { 1.0 } else { 0.0 },
        f32::from_bits(u.dither),
        0.0,
        0.0,
    ]
}

/// `boxes` (stamps' places in their pass and bounds, in order) cut into runs laid at once (see
/// `cs_deposit_run`): each the longest whose bounds together come to little more than theirs one
/// by one (each pixel of a run goes through all its stamps). Each run's first and end, and bounds.
fn deposit_runs(boxes: &[(usize, IRect)]) -> Vec<(usize, usize, IRect)> {
    let area = |r: IRect| u64::from(r.width()) * u64::from(r.height());
    let mut runs: Vec<(usize, usize, IRect)> = Vec::new();
    let mut summed = 0u64;
    for &(k, b) in boxes {
        if b.is_empty() {
            continue;
        }
        if let Some((_, end, union)) = runs.last_mut() {
            let joined = union.union(b);
            if area(joined) <= 2 * (summed + area(b)) + RUN_SPARE {
                *end = k + 1;
                *union = joined;
                summed += area(b);
                continue;
            }
        }
        runs.push((k, k + 1, b));
        summed = area(b);
    }
    runs
}

/// The pixels a run of stamps' bounds may cover together past twice theirs (see [`deposit_runs`]).
const RUN_SPARE: u64 = 64 * 64;
const WET_PASS_SIZE: u64 = std::mem::size_of::<WetPass>() as u64;

/// A smudge stroke in progress: what the brush carries, and what the stroke keeps of its layer and
/// the buffers its compute passes work in (see `smudge.rs`).
struct Smudge {
    layer: LayerId,
    /// What it works in: the layer, or the paint of the layer's store it paints into (`store`).
    into: LayerId,
    store: Option<store::StoreStroke>,
    /// What the brush carries as the passes work in it: a buffer for the compute passes, or the
    /// textures the fragment passes keep it in (see `fragments`). Each of a symmetry's copies of the
    /// stroke carries its own (see [`Carry`]): the copy whose it holds, and what of it the copy's
    /// next stamp reads (kept when another copy's comes in).
    carry: Option<wgpu::Buffer>,
    held: Option<fragments::Held>,
    carries: Vec<Carry>,
    resident: Option<(usize, Kept)>,
    /// It paints wet: what it carries is a pass's plots and the plot carried over between passes.
    wet: bool,
    /// What it keeps besides the layer as it was: paint laid apart, the colour its stamps mixed
    /// (see `grain_once`) and how much of the paint shows at each pixel; wet paint that builds up by
    /// what is left (the modulated mode), how much each pixel has taken so far, 0..1.
    keeps: smudge::Keeps,
    /// A dual brush's paint laid in place: laid apart (into `amount`'s second half) and put
    /// together with its second where either goes (`cs_synthesize`), with the stroke's look and
    /// its second's dual mode + 1 and threshold (the mode 0 once the second is dropped).
    apart: Option<(StrokeStyle, u32, f32)>,
    /// Wet paint: stamps waiting for the rest of their display frame (with their wet-mix scaling
    /// and input time).
    pending: Vec<(StampInstance, [f32; 8], Paced)>,
    /// A smudge: the pass being laid (its display frame, see [`wet_pass`]) and the part of the
    /// layer it reaches, kept as the last pass left it (where its stamps pick up, see
    /// [`Canvas::lay_smudge`]), from that part's corner on.
    pass: Option<(i64, IRect)>,
    passed: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// The tiles of the layer it has written to, and their side (pixels: see `smudge::tile_for`);
    /// and the buffers its passes work in (or the textures, in fragment passes).
    tiles: smudge::Tiles,
    tile: u32,
    window: Option<smudge::Window>,
    frag_window: Option<fragments::FragWindow>,
    /// Whether it has laid anything yet, and whether what it takes couldn't be made since (it lays
    /// nothing more).
    laid: bool,
    stalled: bool,
    /// Where paint laid apart has been put together so far: all of it is put together once more
    /// as the stroke ends, from what the stroke and its second laid in the end.
    synthesized: IRect,
    /// Paint laid in place (not in fragment passes, nor into a store): what it keeps to go back to
    /// as it is laid again (see `rewind.rs`).
    rewind: Option<rewind::Rewind>,
    /// Paint laid apart: where what is put together may no longer be as its paint and its second
    /// now have it (put together there once more as the stroke ends), or (`stale_whole`) anywhere.
    /// Each lot of its stamps and its second's is put together where it went as it is laid.
    stale: IRect,
    stale_whole: bool,
}

/// One copy of a smudge stroke (the stroke itself, or one a symmetry draws of it): each picks up and
/// carries paint along its own path, as the stroke alone would.
#[derive(Default)]
struct Carry {
    started: bool,
    /// Canvas pixels a cell of what the brush carries (see `SMUDGE_GRID`), and the cells the stamp
    /// before reached (-1 before the first).
    scale: f32,
    kept: i32,
    /// Stamps laid so far (for the jitters), and where the last's grid was anchored.
    stamps: u32,
    last_anchor: Option<[f32; 2]>,
    /// Wet paint: the passes laid so far, and the texels a side of the last pass's plots.
    passes: u32,
    plot: u32,
    /// What it carries, put aside while another copy's is in the stroke's carry (made as it is
    /// first put aside), and whether that couldn't be made (it then carries what the others leave).
    aside: Option<Aside>,
    unkept: bool,
}

impl Carry {
    fn new() -> Carry {
        Carry { scale: 1.0, kept: -1, ..Carry::default() }
    }

    /// As it stands, without what it carries put aside.
    fn plain(&self) -> Carry {
        let Carry { started, scale, kept, stamps, last_anchor, passes, plot, aside: _, unkept } = *self;
        Carry { started, scale, kept, stamps, last_anchor, passes, plot, aside: None, unkept }
    }
}

/// Where a copy's carry is put aside (see [`Carry::aside`]): a buffer as big as what it keeps of the
/// stroke's carry buffer, or a texture as big as its grid or carried-over plot (fragment passes).
enum Aside {
    Buffer(wgpu::Buffer),
    Texture(fragments::Tex),
}

/// What of a copy's carry its next stamp reads: a smudge's cells within this many of the grid's
/// middle, or wet paint's carried-over plot (which of the two kept, and its texels), or nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kept {
    Nothing,
    Cells(i32),
    Plot { which: u32, texels: u32 },
}

/// A stamp painted in place: as the GPU draws it, its wet-mix scaling and where it comes in its
/// stroke.
type PacedStamp = (StampInstance, [f32; 8], Paced);

/// The places of the stamps `paced` tells of, those on each of a symmetry's copies of the stroke
/// together (the stroke's own first, then each copy's in turn), each in its order.
fn by_copy(paced: &[Paced]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..paced.len()).collect();
    order.sort_by_key(|&k| paced.get(k).map_or(0, |p| p.copy));
    order
}

impl Smudge {
    /// A carry for each of a symmetry's copies of the stroke that the stamps `paced` tells of are on.
    fn carries_for(&mut self, paced: &[Paced]) {
        let most = paced.iter().map(|p| p.copy).max().unwrap_or(0);
        if self.carries.len() <= most {
            self.carries.resize_with(most + 1, Carry::new);
        }
    }
}

/// A hand-over of the stroke's carry before a piece of its work (see [`carry_hand_overs`]): the
/// piece's place, the copy whose carry goes aside and what of it is kept, and the copy whose comes
/// back and what of it its piece reads.
type HandOver = (usize, Option<(usize, Kept)>, (usize, Kept));

/// Where the stroke's carry changes hands as `pieces` are laid in order, `resident` the copy whose
/// carry is in it (and what of that is kept): before each piece that works in another copy's
/// carry. The hand-overs, and the copy resident after them all.
fn carry_hand_overs(
    resident: Option<(usize, Kept)>,
    pieces: &[smudge::Piece],
) -> (Vec<HandOver>, Option<(usize, Kept)>) {
    let mut resident = resident;
    let mut overs = Vec::new();
    for (k, piece) in pieces.iter().enumerate() {
        let Some((needs, leaves)) = piece.carry_use() else { continue };
        let kept = match resident {
            Some((copy, kept)) if copy == piece.carry => kept,
            // (none resident yet, or since the stroke began again: nothing to put aside, and a copy
            // that has laid nothing since reads nothing from before)
            None if needs == Kept::Nothing => needs,
            _ => {
                overs.push((k, resident, (piece.carry, needs)));
                needs
            }
        };
        resident = Some((piece.carry, leaves.unwrap_or(kept)));
    }
    (overs, resident)
}

/// How much of a wet stroke's paint shows at a pixel, by its glaze: as far as its stamps took it
/// (0), only as far as the strongest stamp over it (1, the Light Glaze), or towards each stamp's
/// transfer and never back (2, the Uniform Glaze). The paint itself is mixed stamp by stamp all
/// the same; the last two are laid apart and shown as far as their own rule built up.
fn wet_rule(style: &StrokeStyle) -> u32 {
    match (style.wet_pull.is_some(), style.rendering) {
        (true, Rendering::Strongest) => 1,
        (true, Rendering::Capped) => 2,
        _ => 0,
    }
}

/// Whether a stroke's texturized grain is laid over its wet paint once, as it ends up, rather
/// than stamp by stamp (where it would wash out as the stamps build up).
fn grain_once(style: &StrokeStyle) -> bool {
    style.paints_in_place()
        && style.grain.is_some()
        && style.grain_mode == GrainMode::Texturized
        && style.grain_depth > 0.0
}

#[derive(Clone, Copy, Debug)]
struct ActiveStroke {
    layer: LayerId,
    style: StrokeStyle,
    bounds: IRect,
    /// Which stroke ended here it is, counted as [`Canvas::strokes_ended`] (0 while it is open).
    number: u64,
    /// Where its own stamps reach, and a dual brush's second's (`bounds` is where either does).
    first: IRect,
    second_reach: IRect,
    /// Painting an adjustment on: the stamps go into the adjustment's mask, not a layer.
    pencil: bool,
    /// A dual brush's second stroke, if it has one.
    second: Option<SecondStroke>,
    /// Lays its pixels only within this (see [`Canvas::lay_within`]).
    within: Option<IRect>,
}

impl ActiveStroke {
    /// A stroke on `layer` in `style` with nothing drawn yet.
    fn new(layer: LayerId, style: StrokeStyle, pencil: bool, within: Option<IRect>) -> ActiveStroke {
        let (bounds, first, second_reach) = (IRect::EMPTY, IRect::EMPTY, IRect::EMPTY);
        ActiveStroke { layer, style, bounds, number: 0, first, second_reach, pencil, second: None, within }
    }
}

/// A dual brush's second stroke, drawn along the open stroke's path into a texture of its own
/// (in the stroke's colour): where the two meet, its coverage combines with the first's by `mode`
/// (a blend mode's number: by that blend of the two amounts; Normal: the second shows where the
/// first doesn't), cut at `threshold` first if that is 0..1. `classic`: by Normal, the colours
/// meet as the classic combine has them, the first's kept whole beside the second's share.
#[derive(Clone, Copy, Debug)]
pub struct SecondStroke {
    pub style: StrokeStyle,
    pub mode: u32,
    pub threshold: f32,
    pub classic: bool,
}

/// Set in a uniform's `dual` (over the dual mode's number + 1): the classic Normal combine.
const DUAL_CLASSIC: u32 = 1 << 16;

impl SecondStroke {
    /// The dual mode's number + 1, with [`DUAL_CLASSIC`] for the classic Normal combine.
    fn uniform_mode(&self) -> u32 {
        (self.mode + 1) | if self.classic { DUAL_CLASSIC } else { 0 }
    }
}

/// A smudge's stamps as [`Op::Stamps`] holds them: each one, its wet paint, when it was laid and
/// what it picks up.
type SmudgedStamps<'a> = (&'a [StampInstance], &'a [[f32; 8]], &'a [Paced], &'a [Option<PickUp>]);

enum Op {
    /// A plugin's filter, drawn as [`Op::FilterSet`] is, in pieces of its own.
    PluginFilter(plugin_filter::FilterValues),
    /// The open stroke's second cleared (a dual brush's stroke begins, with this second).
    ClearSecond(SecondStroke),
    /// The open stroke goes on without its second.
    DropSecond,
    /// The open stroke painting in place goes back to its mark before its stamp of this place (see
    /// [`Canvas::rewound`]).
    RewindInPlace(usize),
    /// The open stroke's second is laid from scratch next: where it reached before, what was put
    /// together of it there is put together again as the stroke ends.
    SecondReached(IRect),
    /// Stamps added to the stroke (`clear`: the stroke is redrawn from scratch).
    Stamps {
        /// Into the stroke's second (a dual brush's).
        second: bool,
        instances: Vec<StampInstance>,
        /// Each stamp's wet-mix scaling (see [`Stamp::wet`]) and where it comes in the stroke, for
        /// the wet paint drawn in place, and what a smudge stamp picks up (see [`Stamp::pick_up`]).
        wet: Vec<[f32; 8]>,
        picks: Vec<Option<PickUp>>,
        times: Vec<Paced>,
        style: StrokeStyle,
        clear: bool,
        layer: LayerId,
        /// Into the adjustment's mask instead of the stroke.
        pencil: bool,
    },
    /// The open stroke's paint is cleared and becomes its colour over `coverage` (a byte a pixel,
    /// `rect`'s rows, 255 all of it): a fill stroke's region (see [`Canvas::fill_stroke`]).
    Region {
        rect: IRect,
        coverage: Vec<u8>,
        colour: [f32; 3],
    },
    Commit(Box<ActiveStroke>),
    /// The next stroke committed changed pixels only within these rectangles: its undo step
    /// keeps only them.
    Within(Vec<IRect>),
    Cancel,
    /// What the stroke has under this rectangle is put aside, for a tip drawn over it.
    SaveTip(IRect),
    /// What was put aside under this rectangle comes back (the tip drawn over it goes).
    Untip(IRect),
    Undo,
    Redo,
    /// A layer cleared, as one undo step keeping what was painted (all of it, or the box given
    /// when nothing is painted outside it).
    Clear(LayerId, Option<IRect>),
    /// Clears a layer without an undo step (scratch canvases).
    Wipe(LayerId),
    /// A layer's colours inverted within a rectangle (its coverage kept), as one undo step keeping
    /// that rectangle.
    Invert(LayerId, IRect),
    /// A layer filled all over with an opaque colour (RGB), as one undo step keeping the whole of
    /// it.
    Fill(LayerId, [u8; 3]),
    /// The document changed structurally; `before` is how it was.
    Record(Box<Document>),
    /// Layers were added as copies: (from, to) pairs.
    Duplicate {
        pairs: Vec<(LayerId, LayerId)>,
        before: Box<Document>,
    },
    /// `upper` is blended into `lower` and removed from the document; `within` (where `upper` is
    /// painted, if known) is all of `lower` that can change, and all its undo step keeps. Each
    /// of `masks` (a layer, its mask) is applied to its layer first, in the same step; with
    /// `drop_lower` (it was hidden), `lower`'s own pixels go first.
    MergeDown {
        upper: LayerId,
        lower: LayerId,
        before: Box<Document>,
        within: Option<IRect>,
        masks: Vec<(LayerId, LayerId)>,
        drop_lower: bool,
    },
    /// `uppers` (bottom first; groups drawn first) are blended into `lower` in turn, as one step,
    /// and removed from the document; each of `masks` (a layer, its mask) applied to its layer
    /// first, and with `drop_lower` (it was hidden) `lower`'s own pixels let go first.
    MergeMany {
        /// Where they are painted, if known: all of `lower` that can change, all the step keeps.
        within: Option<IRect>,
        uppers: Vec<LayerId>,
        lower: LayerId,
        before: Box<Document>,
        masks: Vec<(LayerId, LayerId)>,
        drop_lower: bool,
    },
    /// Layer `layer` multiplied by its mask `mask` in place; the caller removes the mask once
    /// this is queued (`before` is the document with it).
    ApplyMask {
        layer: LayerId,
        mask: LayerId,
        before: Box<Document>,
    },
    /// Group `group` of `before` is drawn into `into`, a new layer.
    Flatten {
        group: LayerId,
        into: LayerId,
        before: Box<Document>,
    },
    /// The layer is copied aside to be transformed.
    TransformBegin(LayerId),
    /// Another layer is copied aside to be transformed with the first.
    TransformAlso(LayerId),
    /// The layer is redrawn from its copy through `to_source` (layer pixels to copy pixels).
    TransformSet {
        to_source: [f32; 9],
        resample: Resample,
    },
    /// The layer is redrawn from its copy as triangles, three corners each of (where it goes,
    /// where it came from) in pixels.
    TransformMesh {
        vertices: Vec<[f32; 4]>,
        resample: Resample,
    },
    /// The next step made is named so.
    Name(String),
    /// A step that changes nothing here, named so (see [`Canvas::record_outside_change`]).
    OutsideChange(String),
    /// Where the history is now is marked.
    Mark,
    /// The steps made since the mark become one.
    Collapse,
    /// Layers mirrored, left to right (`horizontal`) or top to bottom, together as one undo step.
    Flip {
        layers: Vec<LayerId>,
        horizontal: bool,
        /// The document as it was, when that changed too.
        before: Option<Box<Document>>,
    },
    /// Layers' pixels are replaced inside a rectangle each (premultiplied RGBA8, the rectangle's
    /// rows), together as one undo step keeping those rectangles, with the document as it was
    /// (`before`) when that changed too.
    Write {
        layers: Vec<(LayerId, IRect, Vec<u8>)>,
        before: Option<Box<Document>>,
    },
    /// A layer's pixels are replaced with no undo step (during an edit held with `Hold`).
    Put(LayerId, Vec<u8>),
    /// Pixels laid over part of a layer (premultiplied RGBA8, `rect`'s rows), source over, as one
    /// undo step keeping what was there.
    Over {
        layer: LayerId,
        rect: IRect,
        /// What of it is laid (within `rect`).
        within: IRect,
        pixels: Vec<u8>,
    },
    /// A layer redrawn with no undo step from another canvas's layer (`source`, `size` pixels),
    /// each pixel from where `to_source` (3 × 3, rows) takes it there, filtered so.
    RedrawFrom {
        layer: LayerId,
        source: wgpu::TextureView,
        size: (u32, u32),
        to_source: [f32; 9],
        resample: Resample,
    },
    /// Part of a layer's pixels replaced so: the rectangle at (`x`, `y`), `width` x `height`.
    PutRegion {
        layer: LayerId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// A layer's pixels are set aside: what an edit made of many changes goes back to.
    Hold(LayerId),
    /// While the layer held stays held, its changes make no steps of their own (its one step is
    /// made as it is released).
    HoldQuietly,
    /// The held pixels, and the document as it was (`before`), become one undo step (`keep`), or
    /// the pixels are put back.
    Release {
        keep: bool,
        before: Option<Box<Document>>,
    },
    /// The layer being edited is redrawn from its copy through an adjustment.
    FilterSet(Filter),
    /// The liquify field made, with no offsets.
    LiquifyBegin,
    /// The adjustment's painted-on mask made, empty.
    PencilBegin,
    /// A step of the liquify brush: its stamps added up, the field carried along by them.
    LiquifyStamps(Vec<LiquifyStamp>),
    /// The liquify field scaled by this much.
    LiquifyScale(f32),
    /// The liquify field back to no offsets.
    LiquifyClear,
    /// The liquify field's open step closed: what it changed kept to undo, nothing left to redo.
    LiquifyMark,
    /// The liquify field's open step taken back: the field as its last closed step left it.
    LiquifyTakeBack,
    /// The liquify field's last closed step undone, or the last undone done again.
    LiquifyUndo,
    LiquifyRedo,
    /// The liquify field set aside with its steps as its edit ends; taken up again by the edit
    /// begun next, or let go.
    LiquifyKeep,
    LiquifyResume,
    LiquifyForget,
    /// The transform ends: kept as one undo step (keeping only the part `within`, when its layers
    /// changed only there), or put back.
    TransformEnd {
        commit: bool,
        within: Option<IRect>,
    },
}

/// A layer being transformed: its pixels from before, which it is redrawn from.
struct Transforming {
    layer: LayerId,
    before: wgpu::Texture,
    bind: wgpu::BindGroup,
    /// Only what the selection takes moves.
    masked: bool,
    /// The copy alone, for an adjustment's last pass to mix with.
    before_bind: wgpu::BindGroup,
}

/// An adjustment drawn into the layer being edited (begun as a transform is), from its copy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Filter {
    /// In luma and chroma: the chroma turned by `hue` (radians) and scaled by `saturation`, and
    /// `brightness` added to the luma.
    Hsb { hue: f32, saturation: f32, brightness: f32 },
    /// A Gaussian blur of `sigma` canvas pixels.
    Blur { sigma: f32 },
    /// Each pixel pushed away from its neighbours by `amount`.
    Sharpen { amount: f32 },
    /// Fractal noise of `kind` (0 clouds, 1 billows, 2 ridges): `amount`, `frequency` (per canvas
    /// pixel), `octaves` (1..5) and `turbulence` (how much each finer octave keeps); each channel
    /// its own when `multi`; added to the colour, or else mixed in.
    Noise { amount: f32, frequency: f32, octaves: u32, turbulence: f32, kind: u32, multi: bool, added: bool },
    /// Each pixel the mean along `along` (canvas pixels), centred on it.
    Motion { along: [f32; 2] },
    /// Each pixel streaked towards `centre` (canvas pixels) by `amount` of the way. With `toward`
    /// (a unit vector; zero for all round) only the side it points to: all of it straight along,
    /// less the further a pixel's way from the centre turns from it, none from square to it on.
    Zoom { centre: [f32; 2], amount: f32, toward: [f32; 2] },
    /// Red and blue pulled apart: from `centre` (canvas pixels) by `amount` of the distance, less
    /// within `falloff` (0..1 of the half diagonal) of it; or else (`displace`) by `offset` (canvas
    /// pixels) everywhere. `blur` (0..1) smears the fringes along the pull; `transparency` (0..1)
    /// fades the fringes beyond the picture.
    Chromatic {
        centre: [f32; 2],
        amount: f32,
        displace: bool,
        offset: [f32; 2],
        blur: f32,
        falloff: f32,
        transparency: f32,
    },
    /// A halftone of `kind` (0 full colour, 1 screen print, 2 newspaper) with cells `pitch` canvas
    /// pixels across.
    Halftone { pitch: f32, kind: u32 },
    /// The light of a blur (`sigma`) screened over the layer: `amount`, from `threshold` up over
    /// a ramp `transition` (0..1) long, strengthened by `burn` (−0.3..1).
    Bloom { sigma: f32, amount: f32, threshold: f32, transition: f32, burn: f32 },
    /// Each channel through the curves set with [`Canvas::set_table`].
    Curves,
    /// The gradient set with [`Canvas::set_table`] by brightness, `amount` of the way.
    GradientMap { amount: f32 },
    /// Each channel (red, green, blue) shifted in its shadows, midtones and highlights (−1..1).
    ColorBalance { shadows: [f32; 3], midtones: [f32; 3], highlights: [f32; 3] },
    /// The copy moved by the liquify field (begun with [`Canvas::begin_liquify`]), `amount` of it.
    Liquify { amount: f32 },
    /// The copy from `offset` (canvas pixels) away: cloning, painted on.
    Clone { offset: [f32; 2] },
    /// A glitch of `kind` 0 artifact (blocks copied from a few blocks away), 1 wave (rows bent
    /// sideways), 2 signal (bands ghosted sideways), 3 diverge (the channels moved apart in
    /// blocks), `amount` (0..1) of it. `values` are the kind's own: artifact and signal how many and
    /// the block size (0..1), wave the amplitude and frequency (0..1), diverge the red, green and
    /// blue shifts (−1..1). `zoom` (0..1) scales the pattern; `seed` varies it.
    Glitch { kind: u32, amount: f32, values: [f32; 3], zoom: f32, seed: f32 },
}

/// How a liquify stamp moves what is under it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LiquifyMode {
    Push,
    TwirlRight,
    TwirlLeft,
    Pinch,
    Expand,
    /// Drawn in (a negative amount: out) towards its way only, narrower the nearer to 1 `narrow`.
    Lobe {
        narrow: f32,
    },
    Edge,
    Reconstruct,
}

impl LiquifyMode {
    /// The number the shader knows the mode by, and how narrow a lobe is.
    fn code(self) -> (f32, f32) {
        match self {
            LiquifyMode::Push => (0.0, 0.0),
            LiquifyMode::TwirlRight => (1.0, 0.0),
            LiquifyMode::TwirlLeft => (2.0, 0.0),
            LiquifyMode::Pinch => (3.0, 0.0),
            LiquifyMode::Expand => (4.0, 0.0),
            LiquifyMode::Lobe { narrow } => (5.0, narrow),
            LiquifyMode::Edge => (6.0, 0.0),
            LiquifyMode::Reconstruct => (7.0, 0.0),
        }
    }
}

/// One liquify stamp: where and how wide (canvas pixels), the way it goes (one long, for a push, a
/// lobe or an edge) and how much it does: for a push or an edge how far the brush moved, the rest
/// how long it worked (seconds), each times how hard it presses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiquifyStamp {
    pub centre: [f32; 2],
    pub way: [f32; 2],
    pub radius: f32,
    pub amount: f32,
    pub mode: LiquifyMode,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LiquifyUniform {
    stamp: [f32; 4],
    way: [f32; 4],
    canvas: [f32; 4],
    area: [f32; 4],
}

/// An adjustment painted on: how much of each pixel the brush has covered (the stroke format, its
/// red channel read).
struct PencilMask {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// Where it has been painted (canvas pixels): all the adjustment can have changed.
    bounds: IRect,
}

/// The liquify field: offsets (canvas pixels) a pixel shows the copy from, kept at half the
/// canvas's size, and that with the copy for the adjustment's last pass.
struct LiquifyField {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
    /// Field pixels a canvas pixel, across and down.
    scale: [f32; 2],
    /// Where a step works, grown to the widest it has needed (in integers: see `fragments`).
    scratch: Option<LiquifyScratch>,
    /// The field as its last closed step left it, and where it has changed since (field pixels).
    marked: wgpu::Texture,
    changed: IRect,
    /// Its closed steps, oldest first: each as it was on its other side (before it, to undo; after
    /// it, to redo).
    undo: Vec<FieldStep>,
    redo: Vec<FieldStep>,
    bits: Option<fragments::LiquifyBitsScratch>,
}

/// A closed step of the liquify field: the part of the field it changed (field pixels), as that
/// was on the step's other side; nothing, if it changed nothing.
struct FieldStep {
    area: IRect,
    pixels: Option<wgpu::Texture>,
}

impl FieldStep {
    /// What it holds on the GPU, with `per_pixel` bytes a field pixel.
    fn bytes(&self, per_pixel: u64) -> u64 {
        self.pixels.as_ref().map_or(0, |_| u64::from(self.area.width()) * u64::from(self.area.height()) * per_pixel)
    }
}

/// What a step's stamps add up to and the field as they leave it, for a part of the field.
struct LiquifyScratch {
    width: u32,
    height: u32,
    sums: wgpu::TextureView,
    next: wgpu::Texture,
    next_view: wgpu::TextureView,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct FilterUniform {
    a: [f32; 4],
    b: [f32; 4],
    size: [f32; 4],
    c: [f32; 4],
}

struct LayerGpu {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Steps (oldest first) as one: its pixels latest first, so undoing them puts back the oldest
/// last, and the document and selection from before the first that changed them.
fn collapsed(steps: Vec<Step>) -> Step {
    let made = steps.last().map_or(0, |s| s.made);
    let name = steps.iter().rev().find_map(|s| s.name.clone());
    let mut out = Step { made, name, doc: None, pixels: Vec::new(), selection: None, flip: None, stores: Vec::new() };
    for step in steps.into_iter().rev() {
        out.pixels.extend(step.pixels);
        // each layer's store as the first that changed it found it
        for (layer, store) in step.stores {
            out.stores.retain(|(l, _)| *l != layer);
            out.stores.push((layer, store));
        }
        if step.doc.is_some() {
            out.doc = step.doc;
        }
        if step.selection.is_some() {
            out.selection = step.selection;
        }
    }
    out
}

/// Pixels of a layer region from before an edit: on the GPU (the region's size, or the whole
/// layer's for the whole region), or (an older step's on a device of little memory) the region's
/// rows compressed off it until the step is undone.
struct Snapshot {
    layer: LayerId,
    rect: IRect,
    pixels: Held,
}

enum Held {
    Texture(wgpu::Texture),
    /// See [`procraft_engine::applz4`].
    Packed(Vec<u8>),
}

impl Snapshot {
    fn on_gpu(layer: LayerId, rect: IRect, texture: wgpu::Texture) -> Snapshot {
        Snapshot { layer, rect, pixels: Held::Texture(texture) }
    }

    /// Its texture, if it is on the GPU.
    fn texture(&self) -> Option<&wgpu::Texture> {
        match &self.pixels {
            Held::Texture(t) => Some(t),
            Held::Packed(_) => None,
        }
    }

    /// What it takes on the GPU.
    fn bytes(&self) -> u64 {
        match self.pixels {
            Held::Texture(_) => u64::from(self.rect.width()) * u64::from(self.rect.height()) * 4,
            Held::Packed(_) => 0,
        }
    }

    /// What it takes compressed off the GPU.
    fn packed_bytes(&self) -> u64 {
        match &self.pixels {
            Held::Texture(_) => 0,
            Held::Packed(bytes) => bytes.len() as u64,
        }
    }
}

/// A lot of the history's pixels to pack (see [`Canvas::pack_history`]): textures and the region
/// of each to read (from its top left), and where what each packs to goes (none for one that
/// couldn't be read).
type PackLot = (Vec<(wgpu::Texture, IRect)>, mpsc::Sender<Vec<Option<Vec<u8>>>>);

/// The rows read back at once as the history's pixels are packed, bytes (one row at least).
const PACK_BAND: usize = 2 << 20;

/// The thread the history's pixels are packed on, lot after lot, ending once the canvas lets go of
/// where it sends them (see [`pack_region`]). None if it couldn't be made.
fn packer(gpu: &Gpu) -> Option<mpsc::Sender<PackLot>> {
    let (send, lots) = mpsc::channel::<PackLot>();
    let gpu = gpu.clone();
    let made = std::thread::Builder::new().name("history".into()).spawn(move || {
        let mut band = None;
        while let Ok((regions, back)) = lots.recv() {
            let packed = regions.iter().map(|(texture, rect)| pack_region(&gpu, &mut band, texture, *rect)).collect();
            let _ = back.send(packed);
        }
    });
    match made {
        Ok(_) => Some(send),
        Err(e) => {
            log::warn!("the history's pixels can't be packed: {e}");
            None
        }
    }
}

/// `rect` of `texture` compressed (see [`procraft_engine::applz4`]), read back a band of rows at a
/// time through `band` (made, or made bigger, as wanted): neither the whole region nor a buffer
/// its size is ever held (buffers the CPU reads, each of another size, stayed in the process's
/// memory as it went). None if it couldn't be read.
fn pack_region(gpu: &Gpu, band: &mut Option<wgpu::Buffer>, texture: &wgpu::Texture, rect: IRect) -> Option<Vec<u8>> {
    let (width, height) = (rect.width(), rect.height());
    let row = width as usize * 4;
    let padded = row.div_ceil(256) * 256;
    let rows = u32::try_from(PACK_BAND / padded.max(1)).unwrap_or(u32::MAX).clamp(1, height.max(1));
    let size = padded as u64 * u64::from(rows);
    if band.as_ref().is_none_or(|b| b.size() < size) {
        *band = Some(gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("history band"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
    }
    let buffer = band.as_ref()?;
    let read = || -> Option<Vec<u8>> {
        let mut packer = procraft_engine::applz4::Packer::default();
        let mut y = 0;
        while y < height {
            let n = rows.min(height - y);
            // a copy that fails (a texture there was no memory for) leaves what the band held
            let invalid = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let mut encoder =
                gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("history band") });
            gpu.copy_texture_to_buffer(
                &mut encoder,
                copy_at(texture, rect.x0, rect.y0 + y as i32),
                wgpu::TexelCopyBufferInfo {
                    buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded as u32),
                        rows_per_image: Some(n),
                    },
                },
                extent(width, n),
            );
            gpu.queue.submit([encoder.finish()]);
            if pollster::block_on(invalid.pop()).is_some() {
                return None;
            }
            let used = padded as u64 * u64::from(n);
            let (sent, mapped) = mpsc::channel();
            buffer.slice(..used).map_async(wgpu::MapMode::Read, move |r| {
                let _ = sent.send(r);
            });
            gpu.wait().ok()?;
            mapped.recv().ok()?.ok()?;
            {
                let view = buffer.slice(..used).get_mapped_range().ok()?;
                for chunk in view.chunks(padded.max(1)) {
                    packer.push(chunk.get(..row).unwrap_or(chunk));
                }
            }
            buffer.unmap();
            y += n;
        }
        Some(packer.finish())
    };
    let packed = read();
    // (one left mapped, or holding what a failed copy left, is made again)
    if packed.is_none() {
        *band = None;
    }
    packed
}

/// Undo steps' pixels being read back to be kept compressed (see [`Canvas::pack_history`]): the
/// textures read, in order, and each one's rows compressed (none if it couldn't be read), sent
/// back from the thread that does it. What comes back is taken only while the history's
/// textures still hold what was read (`generation`).
struct Packing {
    textures: Vec<wgpu::Texture>,
    generation: u64,
    done: mpsc::Receiver<Vec<Option<Vec<u8>>>>,
}

/// One undoable step: the document as it was (for structural changes) and the pixels it changed.
struct Step {
    /// Which step it was ([`Canvas::steps_made`] once it was made); kept through undo and redo.
    made: u64,
    /// What it did, as undo and redo name it ("Paint stroke"), if it was named.
    name: Option<String>,
    doc: Option<Box<Document>>,
    pixels: Vec<Snapshot>,
    /// The selection to put back (its coverage, or none for nothing selected), when the step
    /// changed it.
    selection: Option<Option<Vec<u8>>>,
    /// Layers flipped (across, or down): undone and redone by flipping them again, nothing kept.
    flip: Option<(Vec<LayerId>, bool)>,
    /// The stores of the layers it made, dried or changed, as each was (none: it had none).
    stores: Vec<(LayerId, Option<LayerStore>)>,
}

impl Step {
    /// What it holds: its pixels on the GPU, and the selection it puts back (a byte a canvas
    /// pixel), so many selection changes can't outgrow the history's budget either.
    fn bytes(&self) -> u64 {
        let selection = self.selection.as_ref().and_then(Option::as_ref).map_or(0, |s| s.len() as u64);
        self.pixels.iter().map(Snapshot::bytes).sum::<u64>() + selection
    }

    /// What its pixels kept compressed off the GPU take.
    fn packed_bytes(&self) -> u64 {
        self.pixels.iter().map(Snapshot::packed_bytes).sum()
    }
}

/// What the canvases' pipelines are made for: what the GPU can do past the least (an old GPU's
/// OpenGL ES 3.1 can't draw into half floats, nor run compute passes in storage buffers, on many).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Abilities {
    /// What strokes build up in: half floats, or where the GPU can't draw into them 8 bits a
    /// channel (faint stamps building up band, and the faintest lay nothing).
    pub(crate) stroke_format: wgpu::TextureFormat,
    /// The format liquify's field takes here, where liquify can run (it adds its stamps up in half
    /// floats, and the field's offsets are floats).
    pub(crate) liquify_format: Option<wgpu::TextureFormat>,
    /// Whether the compute passes run (see [`Gpu::computes`]): without them nothing smudges, wet
    /// paint and paint laid in place are laid dry, and no stroke is laid by its rule.
    pub(crate) computes: bool,
}

impl Abilities {
    pub(crate) fn of(gpu: &Gpu) -> Abilities {
        let floats = gpu.draws_half_floats();
        Abilities {
            stroke_format: if floats { STROKE_FORMAT } else { LAYER_FORMAT },
            liquify_format: floats.then(|| liquify_format(&gpu.adapter)),
            computes: gpu.computes(),
        }
    }
}

/// The compute passes that work in storage buffers: a smudge's and wet paint's (see `smudge`),
/// and stamps laid by their stroke's rule pixel by pixel (see `Canvas::lay_by_rule`), each with
/// what it is given.
pub(crate) struct ComputePipelines {
    stamp_rule: wgpu::ComputePipeline,
    rule_layout: wgpu::BindGroupLayout,
    smudge_layout: wgpu::BindGroupLayout,
    smudge_carry: wgpu::ComputePipeline,
    smudge_dull: wgpu::ComputePipeline,
    smudge_blur_down: wgpu::ComputePipeline,
    smudge_blur_across: wgpu::ComputePipeline,
    smudge_deposit: wgpu::ComputePipeline,
    smudge_deposit_run: wgpu::ComputePipeline,
    smudge_synthesize: wgpu::ComputePipeline,
    smudge_wet_plots: wgpu::ComputePipeline,
}

/// Liquify's stamps added up and the field carried along by them, the format the field takes
/// here, and what that second pass reads.
pub(crate) struct LiquifyPipelines {
    stamp: wgpu::RenderPipeline,
    step: wgpu::RenderPipeline,
    format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
}

/// The pipelines every canvas on a device draws with, made once for the device (see
/// [`crate::Gpu`]): compiling them takes a tablet a second and a half.
pub(crate) struct Pipelines {
    /// A 3D colour table and its sampler, for the display.
    lut_layout: wgpu::BindGroupLayout,
    /// The display's: the canvas, the uniforms and the colour table.
    display_lut_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::BindGroupLayout,
    brush_layout: wgpu::BindGroupLayout,
    sampled_layout: wgpu::BindGroupLayout,
    uniform_layout: wgpu::BindGroupLayout,
    stamp: wgpu::RenderPipeline,
    stamp_max: wgpu::RenderPipeline,
    /// What strokes build up in here (see [`Abilities::stroke_format`]).
    stroke_format: wgpu::TextureFormat,
    /// The compute passes, where the GPU runs them; else the fragment passes in their place.
    compute: Option<ComputePipelines>,
    fragments: Option<fragments::FragmentPipelines>,
    layer: wgpu::RenderPipeline,
    /// A normal layer clipped to its base, drawn onto it in their clipping group.
    layer_atop: wgpu::RenderPipeline,
    blend: wgpu::RenderPipeline,
    solid: wgpu::RenderPipeline,
    commit_paint: wgpu::RenderPipeline,
    commit_erase: wgpu::RenderPipeline,
    commit_locked: wgpu::RenderPipeline,
    thumb: wgpu::RenderPipeline,
    transform: wgpu::RenderPipeline,
    mesh: wgpu::RenderPipeline,
    /// What a transform leaves where it was (with a selection).
    transform_static: wgpu::RenderPipeline,
    transform_layout: wgpu::BindGroupLayout,
    /// Where a layer is painted, across its rows and down its columns; and where it differs from
    /// another.
    bounds_layout: wgpu::BindGroupLayout,
    bounds_rows: wgpu::RenderPipeline,
    bounds_columns: wgpu::RenderPipeline,
    changed_layout: wgpu::BindGroupLayout,
    changed_rows: wgpu::RenderPipeline,
    changed_columns: wgpu::RenderPipeline,
    /// Where each stretch of a layer's rows holds any alpha, and as far as a selection leaves it
    /// (see [`Canvas::row_ends`]).
    row_ends: wgpu::RenderPipeline,
    row_ends_masked: wgpu::RenderPipeline,
    /// A layer mirrored left to right, and top to bottom.
    flip_across: wgpu::RenderPipeline,
    flip_down: wgpu::RenderPipeline,
    invert: wgpu::RenderPipeline,
    /// A layer of the canvas before a crop, seen through it.
    crop_layout: wgpu::BindGroupLayout,
    crop: wgpu::RenderPipeline,
    /// Adjustments: the copy alone, and the passes.
    before_layout: wgpu::BindGroupLayout,
    /// Adjustment passes by their fragment entry.
    filters: HashMap<&'static str, wgpu::RenderPipeline>,
    /// What every adjustment's passes are laid out by, a plugin's filter too.
    filter_layout: wgpu::PipelineLayout,
    /// Liquify's, where the GPU draws into floats.
    liquify: Option<LiquifyPipelines>,
    selection_module: wgpu::ShaderModule,
    display_module: wgpu::ShaderModule,
    display_pipeline_layout: wgpu::PipelineLayout,
    surround_module: wgpu::ShaderModule,
    surround_pipeline_layout: wgpu::PipelineLayout,
    /// A picture round the canvas in place of the grid (drawn with the display's layout).
    surround_picture_module: wgpu::ShaderModule,
    stamp_layout: wgpu::PipelineLayout,
    overlay_module: wgpu::ShaderModule,
    /// Frosted panels: the blur passes and the regions drawn.
    backdrop_module: wgpu::ShaderModule,
    /// A veil over the canvas (see [`Canvas::veil_begin`]): its uniform, and the display's
    /// groups with it.
    veil_layout: wgpu::BindGroupLayout,
    veil_pipeline_layout: wgpu::PipelineLayout,
    /// The pipeline cache they are made with, kept between runs (see `kept`): the screen's
    /// pipelines, made as a window first shows a canvas, as well.
    cache: Option<wgpu::PipelineCache>,
    /// A layer's store's, made the first time a stroke paints into one.
    store: OnceLock<store::StorePipelines>,
}

/// A canvas's own pipelines for drawing to a window, made for each target format as it comes.
#[derive(Default)]
struct ScreenPipelines {
    display: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    surround: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    surround_picture: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    overlay: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    /// The selection's look, per target format and whether it multiplies.
    selection: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    blur: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    frost: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    veil: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

pub struct Canvas {
    /// Its own among the canvases made while the app runs.
    id: u64,
    width: u32,
    height: u32,
    pipelines: std::sync::Arc<Pipelines>,
    screen: ScreenPipelines,
    layers: HashMap<LayerId, LayerGpu>,
    stroke: wgpu::Texture,
    stroke_view: wgpu::TextureView,
    /// Where the open stroke's tip is drawn (see [`Canvas::set_tip`]), and what it covered.
    tip: Option<IRect>,
    tip_backup: Option<wgpu::Texture>,
    /// Where stamps laid by their stroke's rule go before their part of the stroke takes them
    /// (see [`Canvas::lay_by_rule`]), made when first wanted.
    rule_out: Option<wgpu::Buffer>,
    /// The lists of tiles the rule's passes read (see [`RuleLists`]), and the most words one may
    /// hold (see [`RULE_LIST_MOST`]).
    rule_lists: RuleLists,
    rule_list_most: usize,
    /// Work was left out since last asked, for want of what it takes on the GPU.
    work_left_out: bool,
    /// What the fragment passes keep, on a GPU that has them in place of the compute passes.
    fragments: fragments::Fragments,
    /// The finished composite, and the other half of its ping-pong pair: where a layer of a
    /// blend mode other than Normal goes, made the first time one does.
    composite: wgpu::Texture,
    composite_view: wgpu::TextureView,
    composite_second: OnDemand,
    /// Where a group's layers are composited before the group goes onto the stack below: a pair
    /// for each depth of group (made when first needed).
    groups: Vec<([wgpu::Texture; 2], [wgpu::TextureView; 2])>,
    /// Where a clipping group (a layer and those clipped to it) is composited before it goes onto
    /// the stack, and the other half of its pair, for a layer of a blend mode in it; each made the
    /// first time it is wanted. One pair serves every depth: a clipping group holds no group.
    clip_group: OnDemand,
    clip_group_second: OnDemand,
    /// Animation Assist playing: the frame shown (alone, no onion skins).
    play_frame: Option<usize>,
    /// Where a stroke of a blend mode, or one on a locked layer, and a merge are drawn before
    /// they go back into the layer; made the first time one is.
    scratch: OnDemand,
    /// A dual brush's second stroke (see [`SecondStroke`]), made when one is first drawn.
    second_stroke: OnDemand,
    /// The second of the stroke being drawn from the ops (told by [`Op::ClearSecond`]), until it
    /// ends.
    queued_second: Option<SecondStroke>,
    /// A blur's working textures by size and part, kept from one step of an adjustment to the
    /// next (made each step, those the canvas's size were most of a narrow blur's cost on a
    /// tablet); let go when the adjustment ends.
    blur_textures: Mutex<HashMap<(u32, u32, u8), wgpu::TextureView>>,
    /// The copy a transform or adjustment kept of its layer, when it ended without it (let go,
    /// or kept only in part): the next one copies into it.
    spare_before: Option<wgpu::Texture>,
    /// Textures the canvas's size let go (an undo step's, redo cleared by a new step or the
    /// oldest dropped; a layer's nothing refers to any more), a few kept for the next new layer or
    /// step that keeps the whole of a layer: making one takes a tablet 15-25 ms.
    spares: Mutex<Vec<wgpu::Texture>>,
    /// Buffers pixels go up to the layers through, kept mapped for the next upload once the GPU
    /// is done with them (see [`Uploads`]).
    uploads: Uploads,
    sampler: wgpu::Sampler,
    grains_view: wgpu::TextureView,
    grain_sampler: wgpu::Sampler,
    /// The paper's tile (see [`Canvas::set_paper`]), which every stroke takes and the background
    /// shows while there is a paper: all peak (taking all of the paint) until a paper is given.
    paper_texture: wgpu::Texture,
    paper_view: wgpu::TextureView,
    /// The paper as it is: none, or its tile as given and how it is taken.
    paper: Option<CanvasPaper>,
    shapes_view: wgpu::TextureView,
    shape_sampler: wgpu::Sampler,
    /// The shape and grain arrays, and which images of the user's own their spare layers hold;
    /// and whether they hold the images yet (else one-texel stand-ins, for a canvas that takes
    /// only drawn strokes until something wants them).
    shapes: wgpu::Texture,
    grains: wgpu::Texture,
    brush_images: bool,
    /// The open stroke's grain fixed to the canvas, from a picture its size in place of a brush
    /// image (see [`Canvas::set_stroke_grain`]); kept until the stroke has ended.
    stroke_grain: Option<wgpu::TextureView>,
    /// Brush files' grains at their own size, and the one the stroke's bind reads.
    full_grains: FullGrains,
    full_shapes: FullGrains,
    bound_full_grain: Option<u64>,
    shape_sources: SourceSlots,
    grain_sources: SourceSlots,
    /// Full coverage, stood in for the selection when there is none.
    everything: wgpu::TextureView,
    /// Where an adjustment is painted on (Pencil), instead of everywhere the selection takes.
    pencil: Option<PencilMask>,
    liquify: Option<LiquifyField>,
    /// A liquify field set aside as its edit ended (see [`Canvas::keep_liquify`]).
    kept_liquify: Option<LiquifyField>,
    /// An adjustment leaves the layer's alpha as it is (the layer's Alpha Lock).
    filter_keeps_alpha: bool,
    /// The curves or gradient adjustments read (256 RGBA8 entries).
    table: wgpu::Texture,
    table_view: wgpu::TextureView,
    selection: Option<SelectionGpu>,
    /// Shapes, grains and the selection for the stamp shader.
    brush_bind: wgpu::BindGroup,
    /// Every texture slot bound to the stroke texture: for draws that only read the stroke.
    stroke_bind: wgpu::BindGroup,
    /// The picture as shown: smoothed between its pixels, or each a square ([`Target::crisp_from`]).
    display_bind: wgpu::BindGroup,
    crisp_bind: wgpu::BindGroup,
    /// How much the layers but the current one are dimmed on the screen (0 to 1; 0 not at all, see
    /// [`Canvas::set_dim_others`]), and what the screen shows while they are.
    dim_others: f32,
    trace: Option<Trace>,
    /// The table that leaves colours as they are, bound when a target has none.
    identity_lut: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    uniform_bind: wgpu::BindGroup,
    uniform_slots: u64,
    stamp_buffer: wgpu::Buffer,
    stamp_capacity: u64,
    /// The most stamps' work sent to the GPU as one piece (see [`WORK_AT_ONCE`]).
    work_at_once: u64,
    /// The most stamps one render uploads (see [`STAMPS_AT_ONCE`]).
    stamps_at_once: u64,
    /// Bytes of the selection's coverage sent to the GPU.
    selection_sent: u64,
    /// Pieces of work sent early, there being too much for one.
    pieces_sent: u64,
    /// Each piece waited for on the GPU before the one after the next is sent, and pieces of no
    /// more than [`PACED_WORK`] (see [`Canvas::pace`]); and the longest one took since last asked.
    paced: bool,
    paced_longest: std::time::Duration,
    /// A paced canvas's piece sent and not yet waited for, and when it was sent; and whether each
    /// is waited for at once instead (as before: for tests comparing the two).
    paced_in_flight: Option<(wgpu::SubmissionIndex, std::time::Instant)>,
    paced_each: bool,
    /// Compute dispatches recorded for smudges, paint laid in place and stamps laid by their rule.
    dispatched: AtomicU64,
    /// Wet paint and paint laid in place go down a stamp a dispatch, as they did before runs of
    /// stamps were laid at once (see [`Canvas::lay_stamp_by_stamp`]).
    stamp_by_stamp: bool,
    /// Strokes painting in place keep marks to go back to as they are laid again (see `rewind.rs`),
    /// within this many bytes (none: as the device's memory gives them); and the marks made and
    /// gone back to so far.
    rewinds: bool,
    rewind_most: Option<u64>,
    marks_made: u64,
    /// How many windows strokes painting in place have been laid in (see `smudge.rs`): for tests.
    windows_laid: u64,
    rewound: u64,
    /// Whether the open stroke's end may lay again what it has laid (see [`Canvas::may_lay_again`]).
    may_lay_again: bool,
    /// How wide the open stroke's brush is (canvas pixels, see [`Canvas::brush_across`]), if told;
    /// and the side of the tiles a stroke painting in place keeps, where a test sets it.
    brush_across: Option<f32>,
    smudge_tiles: Option<u32>,
    /// Stamps queued to be laid so far, for tests.
    stamps_queued: u64,
    /// Where a dual brush's second was laid before its paint laid in place began (nothing to put
    /// together with yet), or reached before it was laid from scratch: put together there as the
    /// stroke ends.
    second_unsynthesized: IRect,
    /// Where a dual brush's paint laid apart is still to be put together with its second's newest
    /// stamps: put together with the paint's next stamps, in their window (each window copies the
    /// layer and what the stroke keeps in and out, which OpenGL makes dear), or before any other
    /// work. And whether it waits so (else it is put together as the second's stamps come): for
    /// tests.
    synthesis_due: IRect,
    joins_synthesis: bool,
    /// How long a render that shows the canvas lays a stroke laid again as it ends (see
    /// [`RELAY_AT_ONCE`]), and whether one is being laid over several (the picture held meanwhile).
    relay_at_once: std::time::Duration,
    relaying: bool,
    /// The last render that laid a stroke laid again, as sent (its submission, when it was sent, and
    /// how much work), until it is seen done; the most work the next such render lays (see
    /// [`RELAY_GPU_MS`]); and whether it is held to that, its work sent as it is recorded.
    relay_sent: Option<(wgpu::SubmissionIndex, std::time::Instant, u64)>,
    relay_budget: u64,
    relay_paced: bool,
    /// Paint laid in place left for the next render (see [`IN_PLACE_FRAME_MS`]); the last render
    /// that laid such work, as sent (its submission, when, and how much), until it is seen done; and
    /// how fast the GPU gets through such work, as seen (work a millisecond, at least).
    catching_up: bool,
    in_place_sent: Option<(wgpu::SubmissionIndex, std::time::Instant, u64)>,
    in_place_rate: Option<f64>,
    in_place_paced: bool,
    /// How the last plugin filter's draw went, not yet asked for.
    filter_run: Option<plugin_filter::FilterRun>,
    /// How many times the composite has been redrawn.
    composites: u64,
    active: Option<ActiveStroke>,
    smudge: Option<Smudge>,
    /// The open smudge stroke couldn't be begun (what it takes couldn't be made): it does nothing
    /// until it ends. And whether that (or that it couldn't go on) is still to be told.
    smudge_refused: bool,
    smudge_untold: bool,
    /// A layer's pixels set aside by [`Canvas::hold_layer`], and whether its changes meanwhile make
    /// no steps of their own ([`Canvas::hold_layer_quietly`]).
    held: Option<Snapshot>,
    held_quietly: bool,
    /// Part of the composite kept as it was, drawn over the canvas but for a hole (see
    /// [`Canvas::veil_begin`]).
    veil: Option<Veil>,
    /// A colour shown filling what is selected on a layer (see [`Canvas::set_fill_preview`]).
    fill_preview: Option<FillPreview>,
    /// The line where the selection fades out to a tenth shows (see
    /// [`Canvas::set_selection_edge`]).
    selection_edge: bool,
    /// Counts the undo steps ever made, so that a change since some moment shows.
    steps_made: u64,
    /// The steps made when [`Canvas::mark_steps`] was last done.
    mark: Option<u64>,
    /// The name the next step made takes.
    next_name: Option<String>,
    /// Where the next stroke committed changes pixels, if known more closely than its bounds.
    within: Option<Vec<IRect>>,
    /// Where strokes begun from now on lay their pixels, when only part of a layer is laid again
    /// (see [`Canvas::lay_within`]).
    lay_within: Option<IRect>,
    /// Strokes begun from now on are only measured (see [`Canvas::measure`]).
    measuring: bool,
    /// Where the stroke ended last reached, and whether it changed its layer as it went.
    last_ended: Option<(IRect, bool)>,
    /// Strokes are given in another canvas's pixels, drawn here this many times as big, from this
    /// point of those at the top left (see [`Canvas::draw_scaled`]).
    scaled: Option<([f32; 2], f32)>,
    /// Part of the canvas drawn again sharper, shown over it in its place.
    sharp: Option<Sharp>,
    /// The picture round the canvas, by the id it was given, bound to be drawn.
    surround_picture: Option<(u64, wgpu::BindGroup)>,
    smudge_params: wgpu::Buffer,
    /// The slots it holds (a smudge stamp's uniform takes two).
    smudge_capacity: u64,
    /// The most a smudge stroke's window may take, bytes (see `smudge.rs`): what a buffer and a
    /// binding may hold.
    smudge_most: u64,
    /// The most a window laid in buffers may take, bytes: what a buffer and a binding may hold
    /// (see `Canvas::smudge_room_for`); no limit in fragment passes, which lay none.
    smudge_room: u64,
    /// The passes of wet paint a render lays (see [`WetPass`]), and how many it holds.
    wet_params: wgpu::Buffer,
    wet_capacity: u64,
    /// Stand-ins for a smudge's grain buffers when its stroke has none.
    smudge_spare: [wgpu::Buffer; 2],
    /// Stamps of input that hasn't happened yet (predicted), drawn over the canvas for one frame.
    prediction: Vec<StampInstance>,
    /// The open stroke's stamps as laid so far, and a dual brush's second's, so that one redrawn
    /// whole with them still at its start lays only what comes after (see
    /// [`Canvas::replace_stamps`]); none past [`LAID_KEPT_MOST`].
    laid: Option<Vec<Stamp>>,
    laid_second: Option<Vec<Stamp>>,
    /// How many of them there are, however many (see [`Canvas::laid_count`]).
    laid_count: usize,
    laid_second_count: usize,
    /// A stroke redrawn whole is laid whole again, whatever it has laid (see
    /// [`Canvas::lay_ends_whole`]).
    ends_whole: bool,
    /// How many strokes have ended here, and the last put into its layer: its number and the
    /// undo step it made (see [`Canvas::step_of_stroke`]).
    strokes_ended: u64,
    stroke_step: Option<(u64, u64)>,
    ops: Vec<Op>,
    dirty: IRect,
    /// Whether the composite is made around pictures of what isn't being worked on, and them.
    cache_composites: bool,
    caches: Option<Caches>,
    /// Caches being remade a little each render (more layers than fit), and the composite left
    /// as it was until they are ready.
    remake: Option<Remake>,
    /// The textures of caches let go, kept to make the next ones in: four the canvas's size are
    /// slow to make on a tablet (a layer added or deleted, a duplicate, a merge each made them).
    spare_caches: Option<Caches>,
    /// Layers' pixels kept compressed off the GPU: those parked (no texture), and copies of
    /// resident ones unchanged since, so that letting them go again costs nothing.
    parked: HashMap<LayerId, Parked>,
    /// Small pictures of the parked layers, so their thumbnails need no texture.
    pictures: HashMap<LayerId, Pictures>,
    /// Layers whose pixels changed since [`Canvas::take_changed`] took them, so a save reads only
    /// those.
    changed: HashSet<LayerId>,
    /// Each layer's pixels' version, from a count that goes up with every change: thumbnails are
    /// read again only when theirs has.
    versions: HashMap<LayerId, u64>,
    version: u64,
    /// Layers past the budget are still to be parked (a render parks only a few).
    parking_left: bool,
    /// How the last remake of the caches went.
    last_remake: Option<RemakeStats>,
    /// What the layers' textures may take before those needed least lately are parked (0: none
    /// are), and when each was last needed, counted in renders.
    resident_budget: u64,
    needed_at: HashMap<LayerId, u64>,
    renders: u64,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// The history's older pixels being packed (see [`Canvas::pack_history`]), and a count that
    /// goes up whenever its textures' pixels change (a step undone or redone).
    packing: Option<Packing>,
    history_generation: u64,
    /// Where lots to pack are sent (see [`packer`]), made when first wanted.
    packer: Option<mpsc::Sender<PackLot>>,
    /// The bytes of newest steps kept on the GPU, set by tests (else see [`RECENT_HISTORY_SHARE`]).
    recent_history: Option<u64>,
    transforming: Option<Transforming>,
    /// Other layers transformed along with it (layers picked together, the planes of their stores).
    transform_more: Vec<Transforming>,
    /// What layers keep for the brushes that paint into them (see [`LayerStore`]), and the planes
    /// numbered so far.
    stores: HashMap<LayerId, LayerStore>,
    next_plane: u64,
    /// For frosted panels, made when first needed, and how many texels wide their blur is where
    /// it is worked out (see [`BACKDROP_TEXELS`]).
    backdrop: Option<BackdropGpu>,
    backdrop_texels: f32,
    /// Where the composite changed since the glass's scene was drawn (canvas pixels), and how many
    /// times it has been drawn.
    frost_stale: IRect,
    frosts: u64,
}

const PREMULTIPLIED_OVER: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
};

/// The larger of the two: stamps that don't build up (uniform glaze).
/// The target multiplied by what is drawn (its alpha kept).
const MULTIPLY: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Dst,
        dst_factor: wgpu::BlendFactor::Zero,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

const MAXIMUM: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Max,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Max,
    },
};

/// `src · dst.a + dst · (1 − src.a)`, the target's alpha kept: what is drawn shows only where the
/// target is, and as much as it is.
const ATOP: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::DstAlpha,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

/// `dst · (1 − src.a)`: erasing.
const DESTINATION_OUT: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
};

/// A stroke texture canvases of one size take turns to draw their strokes in, so that each
/// needn't hold one of its own: a model's texture sets, one painted at a time. Clones are the
/// same texture.
#[derive(Clone)]
pub struct SharedStroke {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl SharedStroke {
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> SharedStroke {
        let format = gpu.canvas_pipelines().stroke_format;
        let texture = texture(&gpu.device, "shared stroke", width.max(1), height.max(1), format);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        SharedStroke { texture, view }
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }
}

/// An array of brush images (shapes or grains) viewed whole.
fn array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

impl Canvas {
    pub fn new(gpu: &Gpu, doc: &Document) -> Result<Canvas, GpuError> {
        let mut canvas = Canvas::unfilled(gpu, doc)?;
        canvas.fill_rest(gpu, doc);
        Ok(canvas)
    }

    /// A canvas with no layer textures yet, for layers about to come from elsewhere (an artwork
    /// opened, a crop): each is made as its layer goes up, those past the budget being parked
    /// instead, so that a canvas of many layers never holds a texture for every one at once.
    /// [`Canvas::fill_rest`] ends it.
    pub fn unfilled(gpu: &Gpu, doc: &Document) -> Result<Canvas, GpuError> {
        Canvas::make(gpu, doc, None, true)
    }

    /// Makes the textures of the layers that have none and aren't parked (clear).
    pub fn fill_rest(&mut self, gpu: &Gpu, doc: &Document) {
        self.sync_layers(gpu, doc);
    }

    /// A canvas whose strokes are drawn into it from elsewhere ([`Canvas::begin_drawn_stroke`]),
    /// as a model's texture sets take them from the screen: it draws them in `stroke` (shared
    /// with other canvases its size, one stroke open among them at a time), and makes its shape
    /// and grain images only once something wants them.
    pub fn for_drawn_strokes(gpu: &Gpu, doc: &Document, stroke: &SharedStroke) -> Result<Canvas, GpuError> {
        let mut canvas = Canvas::make(gpu, doc, Some(stroke), false)?;
        canvas.fill_rest(gpu, doc);
        Ok(canvas)
    }

    fn make(gpu: &Gpu, doc: &Document, stroke: Option<&SharedStroke>, images: bool) -> Result<Canvas, GpuError> {
        let (width, height) = (doc.width(), doc.height());
        let max = gpu.max_texture_size();
        if width > max || height > max {
            return Err(GpuError::TooLarge(width, height, max));
        }
        let device = &gpu.device;
        let pipelines = gpu.canvas_pipelines();
        let stroke_format = pipelines.stroke_format;
        // the most a smudge's window takes: what a binding holds, or in fragment passes their own
        let smudge_most =
            if pipelines.compute.is_some() { Canvas::smudge_room_for(device) } else { fragments::WINDOW_MOST };
        let smudge_room = if pipelines.compute.is_some() { Canvas::smudge_room_for(device) } else { u64::MAX };
        let fits = stroke.filter(|s| (s.texture.width(), s.texture.height()) == (width, height));
        let (stroke_texture, stroke_view) = match fits {
            Some(s) => (s.texture.clone(), s.view.clone()),
            None => {
                let t = texture(device, "stroke", width, height, stroke_format);
                let v = t.create_view(&wgpu::TextureViewDescriptor::default());
                (t, v)
            }
        };
        let composite = texture(device, "composite", width, height, LAYER_FORMAT);
        let composite_view = composite.create_view(&wgpu::TextureViewDescriptor::default());
        let (shape_images, grain_images) =
            if images { (textures::shapes(), textures::grains()) } else { (Vec::new(), Vec::new()) };
        let (shapes, grains) = if images {
            (brush_images(gpu, "shapes", &shape_images), brush_images(gpu, "grains", &grain_images))
        } else {
            (stand_in_images(gpu, "shapes"), stand_in_images(gpu, "grains"))
        };
        let shapes_view = array_view(&shapes);
        let grains_view = array_view(&grains);
        let mipmapped = |label, address| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                address_mode_u: address,
                address_mode_v: address,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Linear,
                ..Default::default()
            })
        };
        let shape_sampler = mipmapped("shape", wgpu::AddressMode::ClampToEdge);
        let grain_sampler = mipmapped("grain", wgpu::AddressMode::Repeat);
        let table = texture(device, "adjustment table", 256, 1, LAYER_FORMAT);
        let table_view = table.create_view(&wgpu::TextureViewDescriptor::default());
        let everything = coverage_texture(device, &gpu.queue, (1, 1), &[255], IRect::new(0, 0, 1, 1))
            .create_view(&wgpu::TextureViewDescriptor::default());
        let brush_bind = brush_bind(
            device,
            &pipelines.brush_layout,
            [&shapes_view, &grains_view, &everything],
            [&shape_sampler, &grain_sampler],
        );
        let paper_texture = paper_texture(gpu);
        let paper_view = paper_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let stroke_bind =
            quad_bind(device, &pipelines.quad_layout, [&stroke_view; 7], &grains_view, &grain_sampler, &paper_view);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let display_bind = sampled_bind(device, &pipelines.sampled_layout, &composite_view, &sampler);
        let crisp_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("crisp"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let crisp_bind = sampled_bind(device, &pipelines.sampled_layout, &composite_view, &crisp_sampler);
        // two points on a side: each corner its own colour
        let corners: Vec<u8> = (0..8u8).flat_map(|i| [(i >> 2) & 1, (i >> 1) & 1, i & 1, 1].map(|c| c * 255)).collect();
        let identity_lut = lut_bind(gpu, &pipelines.lut_layout, 2, &corners);
        let uniform_slots = 64;
        let (uniform_buffer, uniform_bind) = uniforms(device, &pipelines.uniform_layout, uniform_slots);
        let stamp_capacity = 4096;
        let stamp_buffer = stamp_buffer(device, stamp_capacity);
        let canvas = Canvas {
            id: NEXT_CANVAS.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            pipelines,
            screen: ScreenPipelines::default(),
            layers: HashMap::new(),
            stroke: stroke_texture,
            stroke_view,
            tip: None,
            tip_backup: None,
            rule_out: None,
            rule_lists: RuleLists::default(),
            rule_list_most: RULE_LIST_MOST,
            work_left_out: false,
            fragments: fragments::Fragments::default(),
            composite,
            composite_view,
            composite_second: OnDemand::new("composite 2", width, height, LAYER_FORMAT),
            groups: Vec::new(),
            clip_group: OnDemand::new("clip group", width, height, LAYER_FORMAT),
            clip_group_second: OnDemand::new("clip group 2", width, height, LAYER_FORMAT),
            play_frame: None,
            scratch: OnDemand::new("scratch", width, height, LAYER_FORMAT),
            second_stroke: OnDemand::new("second stroke", width, height, stroke_format),
            queued_second: None,
            blur_textures: Mutex::new(HashMap::new()),
            spare_before: None,
            spares: Mutex::new(Vec::new()),
            uploads: Uploads::default(),
            sampler,
            grains_view,
            grain_sampler,
            paper_texture,
            paper_view,
            paper: None,
            shapes_view,
            shape_sampler,
            everything,
            pencil: None,
            liquify: None,
            kept_liquify: None,
            filter_keeps_alpha: false,
            table,
            table_view,
            selection: None,
            brush_bind,
            stroke_bind,
            display_bind,
            crisp_bind,
            dim_others: 0.0,
            trace: None,
            identity_lut,
            uniform_buffer,
            uniform_bind,
            uniform_slots,
            stamp_buffer,
            stamp_capacity,
            work_at_once: WORK_AT_ONCE,
            stamps_at_once: STAMPS_AT_ONCE,
            pieces_sent: 0,
            selection_sent: 0,
            paced: false,
            paced_longest: std::time::Duration::ZERO,
            paced_in_flight: None,
            paced_each: false,
            dispatched: AtomicU64::new(0),
            stamp_by_stamp: false,
            rewinds: true,
            rewind_most: None,
            marks_made: 0,
            windows_laid: 0,
            rewound: 0,
            may_lay_again: true,
            brush_across: None,
            smudge_tiles: None,
            stamps_queued: 0,
            second_unsynthesized: IRect::EMPTY,
            synthesis_due: IRect::EMPTY,
            joins_synthesis: true,
            relay_at_once: RELAY_AT_ONCE,
            relaying: false,
            relay_sent: None,
            relay_budget: u64::MAX,
            relay_paced: false,
            catching_up: false,
            in_place_sent: None,
            in_place_rate: None,
            in_place_paced: true,
            filter_run: None,
            composites: 0,
            active: None,
            smudge: None,
            smudge_refused: false,
            smudge_untold: false,
            held: None,
            held_quietly: false,
            veil: None,
            fill_preview: None,
            selection_edge: false,
            steps_made: 0,
            mark: None,
            next_name: None,
            within: None,
            lay_within: None,
            measuring: false,
            last_ended: None,
            scaled: None,
            sharp: None,
            surround_picture: None,
            smudge_params: smudge_params(device, 64),
            smudge_spare: [spare_buffer(device), spare_buffer(device)],
            smudge_capacity: 64,
            smudge_most,
            smudge_room,
            wet_params: wet_params(device, 4),
            wet_capacity: 4,
            prediction: Vec::new(),
            laid: None,
            laid_second: None,
            laid_count: 0,
            laid_second_count: 0,
            ends_whole: false,
            strokes_ended: 0,
            stroke_step: None,
            ops: Vec::new(),
            cache_composites: false,
            caches: None,
            remake: None,
            spare_caches: None,
            parked: HashMap::new(),
            pictures: HashMap::new(),
            changed: HashSet::new(),
            versions: HashMap::new(),
            version: 0,
            parking_left: false,
            last_remake: None,
            resident_budget: 0,
            needed_at: HashMap::new(),
            renders: 0,
            dirty: IRect::from_size(width, height),
            undo: Vec::new(),
            redo: Vec::new(),
            packing: None,
            history_generation: 0,
            packer: None,
            recent_history: None,
            transforming: None,
            transform_more: Vec::new(),
            stores: HashMap::new(),
            next_plane: 0,
            backdrop: None,
            backdrop_texels: if gpu.is_weak() { BACKDROP_TEXELS_WEAK } else { BACKDROP_TEXELS },
            frost_stale: IRect::from_size(width, height),
            frosts: 0,
            shapes,
            grains,
            brush_images: images,
            stroke_grain: None,
            full_grains: FullGrains::default(),
            full_shapes: FullGrains::default(),
            bound_full_grain: None,
            shape_sources: SourceSlots::after(shape_images.len()),
            grain_sources: SourceSlots::after(grain_images.len()),
        };
        Ok(canvas)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Its own among the canvases made while the app runs: what was known of another's layers
    /// isn't taken for its own.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Points `style` at `brush`'s own shape and grain images, if it has them, putting them in
    /// the arrays' spare layers first if they aren't there.
    pub fn use_sources(&mut self, gpu: &Gpu, style: &mut StrokeStyle, brush: &Brush) {
        if brush.shape.source.is_some() || brush.grain.source.is_some() {
            self.prepare_brush_images(gpu);
        }
        if let Some(source) = brush.shape.source.as_ref() {
            style.shape = Some(self.shape_sources.layer(gpu, &self.shapes, source));
        }
        if let Some(source) = brush.grain.source.as_ref() {
            style.grain = Some(self.grain_sources.layer(gpu, &self.grains, source));
        }
    }

    /// Makes the shape and grain images now if the canvas goes without them (see
    /// [`Canvas::for_drawn_strokes`]), so the first stroke that wants them doesn't wait.
    pub fn prepare_brush_images(&mut self, gpu: &Gpu) {
        if self.brush_images {
            return;
        }
        let (shape_images, grain_images) = (textures::shapes(), textures::grains());
        self.shapes = brush_images(gpu, "shapes", &shape_images);
        self.grains = brush_images(gpu, "grains", &grain_images);
        self.shape_sources = SourceSlots::after(shape_images.len());
        self.grain_sources = SourceSlots::after(grain_images.len());
        self.brush_images = true;
        self.bind_brush_images(&gpu.device);
    }

    /// Lets go of what is kept only to be quicker next time: the textures of caches let go, a
    /// transform's copy let go, a blur's working textures, the upload buffers (the system short
    /// of memory, or the app put away). Each is made again when next wanted.
    pub fn let_go_of_spares(&mut self) {
        self.spare_caches = None;
        self.spare_before = None;
        self.spares.lock().unwrap_or_else(PoisonError::into_inner).clear();
        self.blur_textures.lock().unwrap_or_else(PoisonError::into_inner).clear();
        // a dual brush's second stroke's, unless one is open (or queued)
        let dual = self.active.is_some_and(|a| a.second.is_some())
            || self.ops.iter().any(|op| match op {
                Op::ClearSecond(_) | Op::DropSecond | Op::Stamps { second: true, .. } => true,
                Op::Commit(stroke) => stroke.second.is_some(),
                _ => false,
            });
        if !dual {
            self.second_stroke.let_go();
        }
        self.uploads.kept.lock().unwrap_or_else(PoisonError::into_inner).clear();
        // made again when a group composites on its own, or a clipping group
        self.groups.clear();
        self.clip_group.let_go();
        self.clip_group_second.let_go();
        // what the screen shows while traced: drawn whole again at the next render
        self.trace = None;
    }

    /// Lets go of the shape and grain images until something wants them again (a canvas left
    /// waiting); not while a stroke is open.
    pub fn let_go_of_brush_images(&mut self, gpu: &Gpu) {
        if !self.brush_images || self.active.is_some() || self.smudge.is_some() || !self.ops.is_empty() {
            return;
        }
        self.shapes = stand_in_images(gpu, "shapes");
        self.grains = stand_in_images(gpu, "grains");
        self.shape_sources = SourceSlots::after(0);
        self.grain_sources = SourceSlots::after(0);
        self.brush_images = false;
        self.prediction.clear();
        self.bind_brush_images(&gpu.device);
    }

    /// `style` reads the brush file's grain `id` (`pixels`, `side` square) in place of the brush
    /// images: each stroke its own, kept on the GPU while it is among the last few used.
    pub fn use_full_grain(&mut self, gpu: &Gpu, style: &mut StrokeStyle, id: u64, side: u32, pixels: &[u8]) {
        if self.full_grains.hold(gpu, id, side, pixels) {
            style.grain = Some(0);
            style.full_grain = Some(id);
            style.grain_side = side as f32;
        }
    }

    /// `style` reads the brush file's shape `id` (`pixels`, `side` square) in place of the brush
    /// images: each stroke its own, kept on the GPU while it is among the last few used.
    pub fn use_full_shape(&mut self, gpu: &Gpu, style: &mut StrokeStyle, id: u64, side: u32, pixels: &[u8]) {
        if self.full_shapes.hold(gpu, id, side, pixels) {
            style.shape = Some(0);
            style.full_shape = Some(id);
        }
    }

    /// How many shape and grain images at their own size (brush files' own, and big pictures) it
    /// holds on the GPU now: the last few used of each, never more.
    pub fn full_images_held(&self) -> (usize, usize) {
        (self.full_shapes.held.len(), self.full_grains.held.len())
    }

    /// [`Canvas::use_full_shape`] for an image given with its smaller levels (see [`grey_levels`]),
    /// so that only copying them is left to do here.
    pub fn use_full_shape_levels(&mut self, gpu: &Gpu, style: &mut StrokeStyle, id: u64, side: u32, levels: &[u8]) {
        if self.full_shapes.hold_levels(gpu, id, side, levels) {
            style.shape = Some(0);
            style.full_shape = Some(id);
        }
    }

    /// [`Canvas::use_full_grain`] for an image given with its smaller levels (see [`grey_levels`]).
    pub fn use_full_grain_levels(&mut self, gpu: &Gpu, style: &mut StrokeStyle, id: u64, side: u32, levels: &[u8]) {
        if self.full_grains.hold_levels(gpu, id, side, levels) {
            style.grain = Some(0);
            style.full_grain = Some(id);
            style.grain_side = side as f32;
        }
    }

    /// `style` reads its shapes from the set `id` (`tips`, each `side` square, in order) in place of
    /// the brush images, each stamp the one its `tip` says: kept on the GPU while it is among the
    /// last few used. A grey byte a pixel for masks, else four (RGBA, straight; see [`TipKind`]).
    /// Nothing if they don't fit (see [`MOST_TIPS`]).
    pub fn use_tip_set(
        &mut self,
        gpu: &Gpu,
        style: &mut StrokeStyle,
        id: u64,
        side: u32,
        tips: &[&[u8]],
        kind: TipKind,
    ) {
        if self.full_shapes.hold_set(gpu, id, side, tips, kind.channels()) {
            style.shape = Some(0);
            style.full_shape = Some(id);
            style.tip_kind = kind;
        }
    }

    /// The open stroke's grain fixed to the canvas is read from `grain` from now on, in place of a
    /// brush image: a picture the canvas's size (square), one grey per pixel, viewed as an array
    /// of one, such as 3D painting reads along a model's three axes. How the grain shows (its
    /// depth, brightness, contrast and blend mode) stays the stroke's. Kept until the stroke has
    /// ended; nothing without an open stroke whose grain is fixed to the canvas.
    pub fn set_stroke_grain(&mut self, device: &wgpu::Device, grain: &wgpu::TextureView) {
        let square = self.width == self.height;
        let Some(active) = self.active.as_mut().filter(|a| square && a.style.canvas_grain().is_some()) else {
            return;
        };
        // one tile the canvas, read texel for texel
        active.style.full_grain = None;
        active.style.grain_side = TEXTURE_SIZE as f32;
        active.style.grain = Some(0);
        active.style.grain_scale = self.width as f32;
        active.style.grain_rotation = 0.0;
        active.style.grain_sharp = false;
        self.stroke_grain = Some(grain.clone());
        self.bind_brush_images(device);
    }

    /// The grains the open stroke reads: its own picture, else the brush images.
    fn grain_view(&self) -> &wgpu::TextureView {
        match self.active.as_ref() {
            Some(a) => self.grain_view_of(&a.style),
            None => self.stroke_grain.as_ref().unwrap_or(&self.grains_view),
        }
    }

    /// The grains a stroke in `style` reads, the open one or one still going on to its layer.
    fn grain_view_of(&self, style: &StrokeStyle) -> &wgpu::TextureView {
        match style.full_grain.and_then(|id| self.full_grains.view(id)) {
            Some(view) => view,
            None => self.stroke_grain.as_ref().unwrap_or(&self.grains_view),
        }
    }

    /// The bind of the shape and grain arrays for a stroke in `style` that reads its own grain or
    /// shape.
    fn full_grain_bind(&self, device: &wgpu::Device, style: &StrokeStyle) -> Option<wgpu::BindGroup> {
        let grain = style.full_grain.and_then(|id| self.full_grains.view(id));
        let shape = style.full_shape.and_then(|id| self.full_shapes.view(id));
        if grain.is_none() && shape.is_none() {
            return None;
        }
        let mask = self.selection.as_ref().map_or(&self.everything, |s| &s.view);
        Some(brush_bind(
            device,
            &self.pipelines.brush_layout,
            [shape.unwrap_or(&self.shapes_view), grain.unwrap_or(&self.grains_view), mask],
            [&self.shape_sampler, &self.grain_sampler],
        ))
    }

    /// Whether it holds its shape and grain images (else stand-ins until something wants them).
    pub fn has_brush_images(&self) -> bool {
        self.brush_images
    }

    /// The binds that hold the shape and grain arrays or the stroke, made again.
    fn bind_brush_images(&mut self, device: &wgpu::Device) {
        self.shapes_view = array_view(&self.shapes);
        self.grains_view = array_view(&self.grains);
        let mask = self.selection.as_ref().map_or(&self.everything, |s| &s.view);
        self.brush_bind = brush_bind(
            device,
            &self.pipelines.brush_layout,
            [&self.shapes_view, &self.grains_view, mask],
            [&self.shape_sampler, &self.grain_sampler],
        );
        self.stroke_bind = quad_bind(
            device,
            &self.pipelines.quad_layout,
            [&self.stroke_view; 7],
            self.grain_view(),
            &self.grain_sampler,
            &self.paper_view,
        );
    }

    /// Whether the queued work or the stroke open reads the shape or grain images: stamps, the
    /// predicted tail, a smudge, or a grain fixed to the canvas.
    fn wants_brush_images(&self) -> bool {
        let grained = |s: &StrokeStyle| s.canvas_grain().is_some() && self.stroke_grain.is_none();
        !self.prediction.is_empty()
            || self.smudge.is_some()
            || self.active.is_some_and(|a| grained(&a.style))
            || self.ops.iter().any(|op| match op {
                Op::Stamps { .. } => true,
                Op::Commit(stroke) => grained(&stroke.style),
                _ => false,
            })
    }

    /// From now on draws its strokes in `stroke` (a texture its size that other canvases take
    /// turns with), letting go of its own; whether it does. Not while a stroke is open.
    pub fn draw_strokes_in(&mut self, gpu: &Gpu, stroke: &SharedStroke) -> bool {
        if self.stroke == stroke.texture {
            return true;
        }
        let fits = (stroke.texture.width(), stroke.texture.height()) == (self.width, self.height);
        let busy = self.active.is_some() || self.smudge.is_some() || self.tip.is_some() || !self.ops.is_empty();
        if !fits || busy {
            return false;
        }
        self.stroke = stroke.texture.clone();
        self.stroke_view = stroke.view.clone();
        self.bind_brush_images(&gpu.device);
        true
    }

    fn full(&self) -> IRect {
        IRect::from_size(self.width, self.height)
    }

    pub fn has_stroke(&self) -> bool {
        self.active.is_some()
    }

    /// The open stroke's tool, if a stroke is open.
    pub fn stroke_tool(&self) -> Option<StrokeTool> {
        self.active.map(|a| a.style.tool)
    }

    /// Whether an undo is possible, counting queued work.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
            || self.ops.iter().any(|op| {
                matches!(
                    op,
                    Op::Commit(_)
                        | Op::Clear(..)
                        | Op::Invert(..)
                        | Op::Fill(..)
                        | Op::Record(_)
                        | Op::OutsideChange(_)
                        | Op::Duplicate { .. }
                        | Op::MergeDown { .. }
                        | Op::MergeMany { .. }
                        | Op::ApplyMask { .. }
                        | Op::Flatten { .. }
                        | Op::TransformEnd { commit: true, .. }
                        | Op::Write { .. }
                        | Op::Flip { .. }
                        | Op::Release { keep: true, .. }
                )
            })
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Drops what could be redone, as a new step would: the canvas is set aside for something new
    /// (a crop), and what was undone on it can no longer come back.
    pub fn forget_redo(&mut self) {
        for dropped in std::mem::take(&mut self.redo) {
            self.keep_spare_snapshot(dropped);
        }
    }

    /// Names the next step made (what undo and redo call it), queued with the work that makes it.
    pub fn name_next_step(&mut self, name: &str) {
        self.ops.push(Op::Name(name.to_owned()));
    }

    /// The name of the step undo would undo next, and of the step redo would redo, as the
    /// history is after the work run so far.
    pub fn undo_name(&self) -> Option<String> {
        self.undo.last().and_then(|s| s.name.clone())
    }

    pub fn redo_name(&self) -> Option<String> {
        self.redo.last().and_then(|s| s.name.clone())
    }

    /// Which step undo would undo next, and redo would redo, numbered as [`Canvas::steps_made`]
    /// counted them when they were made.
    pub fn undo_step(&self) -> Option<u64> {
        self.undo.last().map(|s| s.made)
    }

    pub fn redo_step(&self) -> Option<u64> {
        self.redo.last().map(|s| s.made)
    }

    /// Whether step `made` (numbered as [`Canvas::steps_made`]) can still be undone or redone here.
    pub fn keeps_step(&self, made: u64) -> bool {
        self.undo.iter().chain(&self.redo).any(|s| s.made == made)
    }

    /// Marks where the history is once the queued work is done, for [`Canvas::collapse_steps`].
    pub fn mark_steps(&mut self) {
        self.end_stroke();
        self.ops.push(Op::Mark);
    }

    /// Makes the steps still to undo that were made since the mark one step, which undoes them
    /// all; the mark is used up.
    pub fn collapse_steps(&mut self) {
        self.end_stroke();
        self.ops.push(Op::Collapse);
    }

    /// How many undo steps have ever been made here (queued work not counted until drawn): it
    /// changes whenever something new is done.
    pub fn steps_made(&self) -> u64 {
        self.steps_made
    }

    /// How many times the composite has been redrawn: it changes whenever the picture does.
    pub fn composites(&self) -> u64 {
        self.composites
    }

    /// How many times the glass's scene has been drawn and blurred (see [`Canvas::frost_ready`]).
    pub fn frosts(&self) -> u64 {
        self.frosts
    }

    /// Starts a stroke on `layer` (finishing one still open).
    pub fn begin_stroke(&mut self, layer: LayerId, style: StrokeStyle) {
        self.end_stroke();
        self.may_lay_again = true;
        self.brush_across = None;
        self.prediction.clear();
        self.laid = Some(Vec::new());
        (self.laid_count, self.laid_second_count) = (0, 0);
        let within = self.lay_within;
        self.laid_second = None;
        self.active = Some(ActiveStroke::new(layer, style, false, within));
    }

    /// How a laid stroke is marked in this canvas's stroke (see `STROKE_LAID`).
    fn laid_mode(&self) -> u32 {
        if self.pipelines.stroke_format == LAYER_FORMAT { STROKE_LAID_HALVED } else { STROKE_LAID }
    }

    /// What strokes build up in here: half floats, or 8 bits a channel on a GPU that can't draw
    /// into those.
    pub fn stroke_format(&self) -> wgpu::TextureFormat {
        self.pipelines.stroke_format
    }

    /// Begins a stroke as [`Canvas::begin_stroke`] does, with a dual brush's second (its stamps
    /// given with [`Canvas::add_second_stamps`]).
    pub fn begin_dual_stroke(&mut self, layer: LayerId, style: StrokeStyle, second: SecondStroke) {
        self.begin_stroke(layer, style);
        if let Some(active) = self.active.as_mut() {
            active.second = Some(second);
        }
        // (paint laid in place apart only adds to what the stroke keeps, never reading its second,
        // which only putting it together takes: that is done over the whole stroke as it ends, so
        // laying only the rest of either at the end leaves what laying both whole would)
        self.laid_second = Some(Vec::new());
        if !self.measuring {
            self.ops.push(Op::ClearSecond(second));
        }
    }

    /// Draws more of the open stroke's second.
    pub fn add_second_stamps(&mut self, stamps: &[Stamp]) {
        self.push_stamps_to(stamps, false, true);
        keep_laid(&mut self.laid_second, stamps);
        self.laid_second_count += stamps.len();
    }

    /// Redraws the open stroke's second from scratch with `stamps` (its final form): only those
    /// after the stamps it has laid, if they are still at its start (as [`Canvas::replace_stamps`]).
    pub fn replace_second_stamps(&mut self, stamps: &[Stamp]) {
        if let Some(from) = laid_before(self.laid_second.as_deref(), stamps, !self.ends_with_rest(true)) {
            self.add_second_stamps(stamps.get(from..).unwrap_or_default());
            return;
        }
        self.push_stamps_to(stamps, true, true);
        if self.laid_second.is_some() {
            self.laid_second = (stamps.len() <= LAID_KEPT_MOST).then(|| stamps.to_vec());
        }
        self.laid_second_count = stamps.len();
    }

    /// Ends the open stroke's second with `rest`, the stamps of its final form after the
    /// [`Canvas::laid_second_count`] it has laid (as they still are): only those are laid.
    pub fn end_second_with(&mut self, rest: &[Stamp]) {
        self.add_second_stamps(rest);
    }

    /// How many stamps the open stroke's second has laid (none without one, or when a stroke is
    /// laid whole as it ends, see [`Canvas::lay_ends_whole`]).
    pub fn laid_second_count(&self) -> Option<usize> {
        self.ends_with_rest(true).then_some(self.laid_second_count)
    }

    /// Whether the open stroke (`second`: its second) can end laying only what follows the stamps
    /// it has laid and come out as laid whole. Not a dual brush's part laid in the stroke's
    /// textures by a rule that builds up gradually or towards its transfer: that rounds its sums
    /// to half floats once a lot (see `stamp_rule.wgsl`), so lots cut otherwise come out a little
    /// otherwise, and a dual brush's stroke has always been laid whole again at its end. But the
    /// second of paint laid in place does: laid whole again, it is put together with that paint
    /// over the whole stroke, which on a slow GPU held the next stroke for a second or more after a
    /// big brush's lift; what its lots' rounding changes is within a level here and there (see the
    /// tests). Nor when laying whole is asked for (see [`Canvas::lay_ends_whole`]).
    fn ends_with_rest(&self, second: bool) -> bool {
        let Some(active) = self.active.filter(|_| !self.ends_whole) else { return false };
        let Some(dual) = active.second else { return !second };
        let style = if second { dual.style } else { active.style };
        let by_rule_here = self.pipelines.compute.is_some() || self.pipelines.fragments.is_some();
        style.in_place() || (second && active.style.in_place()) || by_rule(style.rendering).is_none() || !by_rule_here
    }

    /// The open stroke goes on without its second (it was made into a shape).
    pub fn drop_second(&mut self) {
        self.laid_second = None;
        if let Some(active) = self.active.as_mut()
            && active.second.take().is_some()
        {
            self.dirty = self.dirty.union(active.bounds);
            self.ops.push(Op::DropSecond);
        }
    }

    /// Begins a stroke whose pixels another pass draws into [`Canvas::stroke_target`] (3D
    /// painting carries a stroke drawn on the screen onto a model's texture); each draw is told
    /// with [`Canvas::stroke_drawn`], and the stroke ends (into `layer`) as any other.
    pub fn begin_drawn_stroke(&mut self, layer: LayerId, style: StrokeStyle) {
        self.begin_stroke(layer, style);
    }

    /// Where a drawn stroke's pixels go: premultiplied, the canvas's size.
    pub fn stroke_target(&self) -> &wgpu::TextureView {
        &self.stroke_view
    }

    /// The open stroke's pixels as drawn so far (premultiplied, the canvas's size): what 3D
    /// painting carries onto a model.
    pub fn stroke_view(&self) -> &wgpu::TextureView {
        &self.stroke_view
    }

    /// The canvas as composited by the last render (premultiplied, its size, the background in
    /// if shown): what 3D painting shows on a model.
    pub fn composite_view(&self) -> &wgpu::TextureView {
        &self.composite_view
    }

    /// A drawn stroke now reaches `bounds` (canvas pixels): it is shown there, and kept there
    /// when it ends.
    pub fn stroke_drawn(&mut self, bounds: IRect) {
        let full = self.full();
        let Some(active) = self.active.as_mut() else { return };
        let bounds = bounds.intersect(full);
        active.bounds = active.bounds.union(bounds);
        self.dirty = self.dirty.union(bounds);
    }

    /// Draws more of the open stroke.
    pub fn add_stamps(&mut self, stamps: &[Stamp]) {
        self.untip();
        self.push_stamps(stamps, false);
        keep_laid(&mut self.laid, stamps);
        self.laid_count += stamps.len();
    }

    /// Whether the open stroke keeps the stamps it has laid (all but a very long one's), so that
    /// [`Canvas::replace_stamps`] lays only what follows those still at its start.
    pub fn keeps_laid(&self) -> bool {
        self.laid.is_some()
    }

    /// How many stamps the open stroke has laid for good (added since it began or was last redrawn
    /// from scratch; none when a stroke is laid whole as it ends, see [`Canvas::lay_ends_whole`]).
    pub fn laid_count(&self) -> Option<usize> {
        self.ends_with_rest(false).then_some(self.laid_count)
    }

    /// Ends the open stroke with `rest`, the stamps of its final form after the
    /// [`Canvas::laid_count`] it has laid (as they still are): only those are laid.
    pub fn end_with(&mut self, rest: &[Stamp]) {
        self.add_stamps(rest);
    }

    /// Redraws the open stroke from scratch with `stamps` (its final form, e.g. with the end taper).
    /// Those laid so far still at its start stay as they are, and only the rest is laid: a long
    /// stroke of wet paint, laid whole again as the pen lifted, took a tenth of a second or more.
    pub fn replace_stamps(&mut self, stamps: &[Stamp]) {
        let laid = laid_before(self.laid.as_deref(), stamps, !self.ends_with_rest(false));
        if let Some(from) = laid {
            self.add_stamps(stamps.get(from..).unwrap_or_default());
            return;
        }
        self.tip = None;
        self.push_stamps(stamps, true);
        if self.laid.is_some() {
            self.laid = (stamps.len() <= LAID_KEPT_MOST).then(|| stamps.to_vec());
        }
        self.laid_count = stamps.len();
    }

    /// Redraws the open stroke from scratch as [`Canvas::replace_stamps`] does, given its final
    /// stamps from the `from`th on: those before are the first it laid, as they still are (only
    /// the rest of a long stroke's end is made). False, doing nothing, if it no longer keeps those
    /// (a very long stroke): it is to be given whole.
    pub fn replace_stamps_after(&mut self, from: usize, rest: &[Stamp]) -> bool {
        let Some(before) = self.laid.as_ref().and_then(|laid| laid.get(..from)) else { return false };
        let all = [before, rest].concat();
        self.replace_stamps(&all);
        true
    }

    /// [`Canvas::replace_stamps_after`] for the open stroke's second (see
    /// [`Canvas::replace_second_stamps`]).
    pub fn replace_second_stamps_after(&mut self, from: usize, rest: &[Stamp]) -> bool {
        let Some(before) = self.laid_second.as_ref().and_then(|laid| laid.get(..from)) else { return false };
        let all = [before, rest].concat();
        self.replace_second_stamps(&all);
        true
    }

    /// Whether the open stroke can show a tip (see [`Canvas::set_tip`]): one built up in the
    /// stroke texture, not painted in place or onto an adjustment, nor a dual brush's: its second
    /// isn't there yet to cut it.
    pub fn shows_tip(&self) -> bool {
        self.active.is_some_and(|a| !a.pencil && !a.style.in_place() && a.second.is_none())
    }

    /// The open stroke's tip, drawn over it until the next stamps or tip: its last stamps as
    /// they'd be drawn were it to end now.
    pub fn set_tip(&mut self, stamps: &[Stamp]) {
        self.untip();
        if !self.shows_tip() || stamps.is_empty() {
            return;
        }
        let at = self.ops.len();
        // (measured, it counts where the stroke reaches, as drawn)
        let bounds = self.push_stamps(stamps, false);
        if bounds.is_empty() || self.measuring {
            return;
        }
        self.ops.insert(at, Op::SaveTip(bounds));
        self.tip = Some(bounds);
    }

    /// Takes the tip off the open stroke.
    fn untip(&mut self) {
        if let Some(rect) = self.tip.take() {
            self.dirty = self.dirty.union(rect);
            self.ops.push(Op::Untip(rect));
        }
    }

    /// Queues `stamps` into the open stroke (`clear`: from scratch); where they reach.
    fn push_stamps(&mut self, stamps: &[Stamp], clear: bool) -> IRect {
        self.push_stamps_to(stamps, clear, false)
    }

    /// As [`Canvas::push_stamps`], into the open stroke's second if `second` (none without one).
    fn push_stamps_to(&mut self, stamps: &[Stamp], clear: bool, second: bool) -> IRect {
        // given in another canvas's pixels: drawn here as much bigger
        let mapped: Vec<Stamp>;
        let stamps = match self.scaled {
            Some((origin, k)) => {
                mapped = stamps.iter().map(|s| scaled_stamp(s, origin, k)).collect();
                &mapped[..]
            }
            None => stamps,
        };
        let full = self.full();
        // where the GPU runs the rule's pass (see `Canvas::lay_by_rule`), or lays every stroke by
        // its rule in fragment passes
        let by_rule_here = self.pipelines.compute.is_some() || self.pipelines.fragments.is_some();
        let Some(active) = self.active.as_mut() else { return IRect::EMPTY };
        let style = match (second, active.second) {
            (false, _) => active.style,
            (true, Some(s)) => s.style,
            (true, None) => return IRect::EMPTY,
        };
        let scale = self.scaled.map(|(_, k)| k);
        let drawn_at = |s: &Stamp| {
            let radius = drawn_radius(&style, s.radius, s.taper);
            scale.map_or(radius, |k| scaled_radius(&style, radius, k))
        };
        let reach = |s: &Stamp| {
            let radius = drawn_at(s);
            let tall = if s.roundness.is_finite() { s.roundness.clamp(1.0, MOST_ROUNDNESS) } else { 1.0 };
            IRect::around(s.center, radius * tall * std::f32::consts::SQRT_2)
        };
        let drawn: Vec<&Stamp> =
            stamps.iter().filter(|s| s.center.is_finite() && s.radius.is_finite() && s.alpha.is_finite()).collect();
        // where all of them reach, though only those reaching where the stroke is laid are drawn
        // (each pixel built up from its own stamps alone: never a stroke laid in place)
        let bounds = drawn.iter().fold(IRect::EMPTY, |b, s| b.union(reach(s))).intersect(full);
        let within = active.within.filter(|_| !style.in_place());
        let drawn: Vec<&Stamp> =
            drawn.into_iter().filter(|s| within.is_none_or(|w| !reach(s).intersect(w).is_empty())).collect();
        if clear && !second {
            if !self.measuring {
                self.dirty = self.dirty.union(active.bounds);
            }
            // (a dual brush's second shows wherever it reaches, past the first's stamps too)
            let past = if active.second.is_some() { active.second_reach } else { IRect::EMPTY };
            active.bounds = bounds.union(past);
        } else {
            active.bounds = active.bounds.union(bounds);
        }
        match (second, clear) {
            (false, true) => active.first = bounds,
            (false, false) => active.first = active.first.union(bounds),
            (true, true) => {
                // (what was put together where it reached is put together again as the stroke ends)
                if !self.measuring && !active.second_reach.is_empty() {
                    self.ops.push(Op::SecondReached(active.second_reach));
                }
                active.second_reach = bounds;
            }
            (true, false) => active.second_reach = active.second_reach.union(bounds),
        }
        if self.measuring {
            return bounds;
        }
        let wet: Vec<[f32; 8]> =
            drawn.iter().map(|s| s.wet.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 })).collect();
        let picks: Vec<Option<PickUp>> = drawn.iter().map(|s| s.pick_up).collect();
        let times: Vec<Paced> = drawn
            .iter()
            .map(|s| Paced {
                time_ms: if s.time_ms.is_finite() { s.time_ms } else { 0.0 },
                distance: if s.distance.is_finite() { s.distance } else { 0.0 },
                copy: usize::from(s.copy),
            })
            .collect();
        // laid by the stroke's rule, a gradual stroke builds up pixel by pixel; where the GPU can't
        // run the rule, it is drawn over as its prediction is (each stamp standing in for it)
        let per_pixel = !style.in_place() && by_rule_here;
        let instances: Vec<StampInstance> = drawn
            .iter()
            .map(|s| {
                let radius = drawn_at(s);
                let (alpha, transfer) = capped_alpha(&style, by_rule_here, s, per_pixel);
                StampInstance {
                    center: [s.center.x, s.center.y],
                    radius,
                    alpha,
                    angle: if s.angle.is_finite() { s.angle } else { 0.0 },
                    roundness: if s.roundness.is_finite() { s.roundness.clamp(0.05, MOST_ROUNDNESS) } else { 1.0 },
                    grain_offset: if s.grain_offset.is_finite() {
                        [s.grain_offset.x, s.grain_offset.y]
                    } else {
                        [0.0; 2]
                    },
                    flip: stamp_extras(s).0,
                    tint: stamp_extras(s).1,
                    brightness_add: stamp_extras(s).2,
                    grain_turn: if s.grain_turn.is_finite() { s.grain_turn } else { 0.0 },
                    look: stamp_look(s),
                    // the bleed up to 2 (the pressure's and the lean's), the rest 0..1
                    more: [(s.grain_press, 1.0), (s.grain_bleed, 2.0), (transfer, 1.0), (s.attack, 1.0)]
                        .map(|(v, most)| if v.is_finite() { v.clamp(0.0, most) } else { 0.0 }),
                    tip: s.tip.min(MOST_TIPS - 1) as f32,
                    lightness: if s.lightness.is_finite() { s.lightness.clamp(0.0, 1.0) } else { 1.0 },
                    threshold: s.threshold.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }),
                }
            })
            .collect();
        self.dirty = self.dirty.union(bounds);
        self.stamps_queued += instances.len() as u64;
        if !instances.is_empty() || clear {
            let pencil = active.pencil;
            // drawn from scratch: what is still queued of it would be laid only to be cleared (a
            // shape dragged about draws its stroke again at each move, faster than frames come)
            if clear && !pencil && !second {
                drop_superseded_stamps(&mut self.ops, active.layer);
            }
            self.ops.push(Op::Stamps {
                instances,
                wet,
                picks,
                times,
                style,
                clear: clear && !pencil,
                layer: active.layer,
                pencil,
                second,
            });
        }
        bounds
    }

    /// Puts the open stroke into its layer (undoably).
    /// Stamps for where the input is predicted to go next: drawn over the canvas until replaced,
    /// never into the layer. Only painting strokes show them.
    pub fn set_prediction(&mut self, stamps: &[Stamp]) {
        self.prediction.clear();
        // (a dual brush's not: drawn over the canvas, it couldn't be cut by its second; nor paint
        // laid in place: drawn over every layer, its stamps show none of what it is laid on, a
        // block of colour that the stroke then isn't)
        let Some(style) = self
            .active
            .filter(|a| a.second.is_none())
            .map(|a| a.style)
            .filter(|s| s.tool == StrokeTool::Paint && !s.paints_in_place())
        else {
            return;
        };
        self.prediction.extend(
            stamps.iter().filter(|s| s.center.is_finite() && s.radius.is_finite() && s.alpha.is_finite()).map(|s| {
                // (drawn over the canvas a stamp at a time, by the overlay)
                let (alpha, transfer) = capped_alpha(&style, false, s, false);
                StampInstance {
                    center: [s.center.x, s.center.y],
                    radius: drawn_radius(&style, s.radius, s.taper),
                    alpha,
                    angle: if s.angle.is_finite() { s.angle } else { 0.0 },
                    roundness: if s.roundness.is_finite() { s.roundness.clamp(0.05, MOST_ROUNDNESS) } else { 1.0 },
                    grain_offset: [0.0; 2],
                    flip: stamp_extras(s).0,
                    tint: stamp_extras(s).1,
                    brightness_add: stamp_extras(s).2,
                    grain_turn: 0.0,
                    look: stamp_look(s),
                    // the bleed up to 2 (the pressure's and the lean's), the rest 0..1
                    more: [(s.grain_press, 1.0), (s.grain_bleed, 2.0), (transfer, 1.0), (s.attack, 1.0)]
                        .map(|(v, most)| if v.is_finite() { v.clamp(0.0, most) } else { 0.0 }),
                    tip: s.tip.min(MOST_TIPS - 1) as f32,
                    lightness: if s.lightness.is_finite() { s.lightness.clamp(0.0, 1.0) } else { 1.0 },
                    threshold: s.threshold.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }),
                }
            }),
        );
    }

    pub fn end_stroke(&mut self) {
        self.prediction.clear();
        self.laid = None;
        self.laid_second = None;
        self.untip();
        if let Some(mut active) = self.active.take() {
            self.last_ended = Some((active.bounds, active.style.in_place()));
            if !self.measuring {
                self.strokes_ended += 1;
                active.number = self.strokes_ended;
                self.ops.push(Op::Commit(Box::new(active)));
            }
        }
    }

    /// How many strokes have ended here: the last one's number, for [`Canvas::step_of_stroke`].
    pub fn strokes_ended(&self) -> u64 {
        self.strokes_ended
    }

    /// The undo step stroke `number` (see [`Canvas::strokes_ended`]) made, once it has been put
    /// into its layer, if it is the last stroke put into one and made a step (one painted on an
    /// adjustment, or that laid nothing, makes none).
    pub fn step_of_stroke(&self, number: u64) -> Option<u64> {
        self.stroke_step.filter(|&(n, _)| n == number).map(|(_, step)| step)
    }

    /// Strokes redrawn whole as they end are laid whole again, as if none of their stamps had been
    /// laid: for tests comparing the two.
    #[doc(hidden)]
    pub fn lay_ends_whole(&mut self, on: bool) {
        self.ends_whole = on;
    }

    /// Strokes begun from now on lay their pixels only within `rect` (none: wherever they reach),
    /// for part of a layer laid again: what they reach outside it is left as it is, and their stamps
    /// there aren't drawn. A stroke laid in place (smudging, painting wet) isn't held to it.
    pub fn lay_within(&mut self, rect: Option<IRect>) {
        self.lay_within = rect;
    }

    /// With `on`, strokes begun from now on are only measured: where each would reach is found
    /// ([`Canvas::last_stroke`] as it ends) and nothing is drawn or kept. Without, they are drawn
    /// again.
    pub fn measure(&mut self, on: bool) {
        self.prediction.clear();
        self.measuring = on;
    }

    /// Where the stroke ended last reached (all of it, wherever [`Canvas::lay_within`] laid it),
    /// and whether it changed its layer as it went (smudging, painting wet); none before any.
    pub fn last_stroke(&self) -> Option<(IRect, bool)> {
        self.last_ended
    }

    /// Lays `pixels` (premultiplied RGBA8, the rows of `rect`) over `layer` there, source over, as a
    /// stroke is laid: one undo step keeping what was there. Only within the rectangle
    /// [`Canvas::lay_within`] says, if it says one; nothing while measuring (see
    /// [`Canvas::measure`]). Pixels of the wrong size are left out.
    pub fn lay_over(&mut self, layer: LayerId, rect: IRect, pixels: Vec<u8>) {
        if self.measuring || rect.is_empty() || pixels.len() != rect.width() as usize * rect.height() as usize * 4 {
            return;
        }
        self.end_stroke();
        let within = self.lay_within.map_or(rect, |w| rect.intersect(w));
        if within.is_empty() {
            return;
        }
        self.ops.push(Op::Over { layer, rect, within, pixels });
    }

    /// The open stroke's paint becomes its colour over `coverage` (a byte a pixel, `rect`'s rows,
    /// 255 all of it) and nothing else, whatever it held: the region a stroke that fills what it
    /// encloses fills. It shows and is laid as any stroke's paint is (its opacity, the grain fixed
    /// to the canvas, the paper, its blend, the alpha lock, erasing), as often as the region
    /// changes; what keeps it inside the selection is the caller's. A stroke laid in place, a
    /// smudge or one with a second takes none, nor does a coverage of the wrong size.
    pub fn fill_stroke(&mut self, rect: IRect, coverage: Vec<u8>) {
        let Some(active) = self.active.as_mut() else { return };
        let fits = coverage.len() == rect.width() as usize * rect.height() as usize;
        if active.style.in_place() || active.second.is_some() || active.pencil || !fits {
            return;
        }
        // only the canvas's part of it
        let on = rect.intersect(IRect::from_size(self.width, self.height));
        let coverage = if on == rect {
            coverage
        } else {
            let (w, x0) = (rect.width() as usize, (on.x0 - rect.x0) as usize);
            let rows = (on.y0 - rect.y0) as usize..(on.y1 - rect.y0) as usize;
            let row = |y: usize| coverage.get(y * w + x0..y * w + x0 + on.width() as usize).unwrap_or_default();
            rows.flat_map(row).copied().collect()
        };
        let rect = on;
        // where its paint was is drawn again too, cleared
        self.dirty = self.dirty.union(active.bounds).union(rect);
        active.bounds = active.bounds.union(rect);
        active.first = active.bounds;
        if self.measuring {
            return;
        }
        self.prediction.clear();
        // a tip shown goes first, so nothing put back from under it comes over the region
        let colour = active.style.color.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 });
        self.untip();
        // what is still queued of it, last, would only be cleared
        if matches!(self.ops.last(), Some(Op::Region { .. })) {
            self.ops.pop();
        }
        self.ops.push(Op::Region { rect, coverage, colour });
    }

    /// Whether strokes are only being measured (see [`Canvas::measure`]).
    pub fn measuring(&self) -> bool {
        self.measuring
    }

    /// Strokes given from now on are in another canvas's pixels, `scale` of this one's each, the
    /// point `origin` of those at this one's top left: drawn here as much bigger (their stamps,
    /// their moving grain and the grain fixed to the canvas with them), for part of that canvas
    /// drawn sharper.
    pub fn draw_scaled(&mut self, origin: [f32; 2], scale: f32) {
        let ok = origin.iter().all(|v| v.is_finite()) && scale.is_finite() && scale > 0.0;
        self.scaled = ok.then_some((origin, scale));
    }

    /// Redraws `layer` from another canvas's layer `source` (`size` pixels, premultiplied), each
    /// pixel here from where `to_source` takes it there (pixel middles at halves), filtered as
    /// `resample` says; no undo step.
    pub fn redraw_from(
        &mut self,
        layer: LayerId,
        source: wgpu::TextureView,
        size: (u32, u32),
        to_source: Affine,
        resample: Resample,
    ) {
        let t = to_source;
        let to_source = [t.a, t.c, t.e, t.b, t.d, t.f, 0.0, 0.0, 1.0];
        self.ops.push(Op::RedrawFrom { layer, source, size, to_source, resample });
    }

    /// Layer `layer`'s pixels for another canvas to read (see [`Canvas::redraw_from`]), as they are
    /// once the work queued is done (done here), given their texture again if they were put away.
    pub fn layer_to_read(&mut self, gpu: &Gpu, doc: &mut Document, layer: LayerId) -> Option<wgpu::TextureView> {
        self.render(gpu, doc, None);
        if !self.layers.contains_key(&layer) {
            self.restore(gpu, layer);
        }
        self.layers.get(&layer).map(|l| l.view.clone())
    }

    /// Shows `picture` (its top left `size` pixels, premultiplied, as composited) over the canvas
    /// rectangle `rect` (left, top, width, height in canvas pixels, fractions allowed) in place of
    /// the canvas there: part of it drawn again at the target's resolution, copied now. None takes
    /// it away.
    pub fn set_sharp(&mut self, gpu: &Gpu, picture: Option<(&wgpu::Texture, (u32, u32), [f32; 4])>) {
        self.sharp = None;
        let Some((source, (w, h), rect)) = picture else { return };
        let fits = w > 0 && h > 0 && w <= source.width() && h <= source.height();
        if !fits || !rect.iter().all(|v| v.is_finite()) || rect[2] <= 0.0 || rect[3] <= 0.0 {
            return;
        }
        let device = &gpu.device;
        let texture = texture(device, "sharp", w, h, LAYER_FORMAT);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("sharp") });
        encoder.copy_texture_to_texture(copy_at(source, 0, 0), copy_at(&texture, 0, 0), extent(w, h));
        gpu.queue.submit([encoder.finish()]);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = sampled_bind(device, &self.pipelines.sampled_layout, &view, &self.sampler);
        self.sharp = Some(Sharp { rect, _texture: texture, bind });
    }

    /// The composite's texture (see [`Canvas::composite_view`]).
    pub fn composite_texture(&self) -> &wgpu::Texture {
        &self.composite
    }

    /// Whether work is queued, or the picture is to be composited again: what shows is about to
    /// change.
    pub fn changes_queued(&self) -> bool {
        !self.ops.is_empty() || !self.dirty.is_empty() || self.active.is_some()
    }

    /// Whether part of the canvas shows drawn again sharper (see [`Canvas::set_sharp`]).
    pub fn shows_sharp(&self) -> bool {
        self.sharp.is_some()
    }

    /// Whether work queued and not yet done changes `layer`'s pixels (a stroke open on it counts).
    pub fn writes_queued(&self, layer: LayerId) -> bool {
        self.ops_layers().1.contains(&layer)
    }

    /// Ends the open stroke as [`Canvas::end_stroke`] does, knowing that it changes pixels only
    /// within `rects` (a stroke drawn in from elsewhere, whose reach is known more closely than
    /// its bounds): its undo step keeps only what is under them, and none if they are empty.
    pub fn end_stroke_within(&mut self, rects: Vec<IRect>) {
        self.prediction.clear();
        self.laid = None;
        self.laid_second = None;
        self.untip();
        if let Some(mut active) = self.active.take() {
            self.strokes_ended += 1;
            active.number = self.strokes_ended;
            self.ops.push(Op::Within(rects));
            self.ops.push(Op::Commit(Box::new(active)));
        }
    }

    /// Sends stamps to the GPU in pieces of at most this much work, in place of [`WORK_AT_ONCE`]:
    /// for tests.
    #[doc(hidden)]
    pub fn set_work_at_once(&mut self, work: u64) {
        self.work_at_once = work;
    }

    /// Uploads at most this many stamps in a render, in place of [`STAMPS_AT_ONCE`]: for tests.
    #[doc(hidden)]
    pub fn set_stamps_at_once(&mut self, stamps: u64) {
        self.stamps_at_once = stamps.max(1);
    }

    /// How many stamps have been queued to be laid so far (each lot of a stroke's, and its
    /// second's): for tests counting what an end lays.
    #[doc(hidden)]
    pub fn stamps_queued(&self) -> u64 {
        self.stamps_queued
    }

    /// The open stroke's brush is `diameter` canvas pixels across at its widest: painting in place, the
    /// tiles it keeps of its layer are sized to it (see `smudge::tile_for`). Told after it begins.
    pub fn brush_across(&mut self, diameter: f32) {
        self.brush_across = diameter.is_finite().then_some(diameter);
    }

    /// The side of the tiles strokes painting in place keep (none: sized to their brush): for tests
    /// comparing the two.
    #[doc(hidden)]
    pub fn set_smudge_tiles(&mut self, side: Option<u32>) {
        self.smudge_tiles = side.filter(|&s| s == smudge::TILE || s == smudge::THIN_TILE);
    }

    /// The side of the tiles the open stroke painting in place keeps, once it keeps some: for tests.
    #[doc(hidden)]
    pub fn smudge_tile_side(&self) -> Option<u32> {
        self.smudge.as_ref().map(|s| s.tile)
    }

    /// Whether the open stroke's end may lay again stamps it has laid (its tapers): painting in
    /// place, it keeps marks to go back to then (see `rewind.rs`), which take copies of what it
    /// writes as it goes. Told after it begins (it may, until told otherwise).
    pub fn may_lay_again(&mut self, may: bool) {
        self.may_lay_again = may;
    }

    /// Whether strokes painting in place keep marks to go back to as they are laid again (see
    /// `rewind.rs`), and within how many bytes (none: as the device's memory gives them): for tests
    /// comparing them with strokes laid again from scratch.
    #[doc(hidden)]
    pub fn set_rewinds(&mut self, on: bool, most: Option<u64>) {
        self.rewinds = on;
        self.rewind_most = most;
    }

    /// The marks strokes painting in place have made to go back to so far, and how many times they
    /// went back to one; and the bytes the open stroke's marks take on the GPU.
    pub fn rewinds_made(&self) -> (u64, u64, u64) {
        let bytes = self.smudge.as_ref().and_then(|s| s.rewind.as_ref()).map_or(0, rewind::Rewind::bytes);
        (self.marks_made, self.rewound, bytes)
    }

    /// Lays a stroke laid again as it ends for at most this long in a render that shows the canvas,
    /// in place of [`RELAY_AT_ONCE`]: for tests (none, a piece of its work a render).
    #[doc(hidden)]
    pub fn set_relay_at_once(&mut self, most: std::time::Duration) {
        self.relay_at_once = most;
    }

    /// Whether a stroke laid again as it ends is still being laid, a share at each render that shows
    /// the canvas (the picture held as it was until it is all laid).
    pub fn relaying(&self) -> bool {
        self.relaying
    }

    /// Whether paint laid in place is waiting for the GPU to get through what came before (see
    /// [`IN_PLACE_FRAME_MS`]): the stroke shown so far as laid, and more laid at each render.
    pub fn catching_up(&self) -> bool {
        self.catching_up
    }

    /// Whether renders that show the canvas have work to lay a share at a time, or work queued
    /// for the next one to take: a stroke's end laid again, paint laid in place catching up, any
    /// queued op. A render that shows nothing (a thumbnail's, a read of the layers) lays all of it
    /// at once, holding whatever waits on the canvas meanwhile. A stroke still open doesn't count:
    /// its work comes as the pen moves, so a read waiting for it would wait until it ended (and
    /// take some of it), only what came before it, an ended stroke's end among it.
    pub fn lays_over_frames(&self) -> bool {
        if self.active.is_some() {
            return self.ops.iter().any(|op| matches!(op, Op::Commit(_) | Op::Cancel));
        }
        self.relaying || self.catching_up || !self.ops.is_empty()
    }

    /// The most work of paint laid in place a render lays (see [`IN_PLACE_FRAME_MS`]): as much as
    /// the GPU gets through in that while, by the fastest it was seen to (each sighting counting a
    /// little less as more come, so that a GPU slowing down is followed), and [`IN_PLACE_LEAST`] at
    /// least; all of it before that is known, or in a render that doesn't show the canvas. The last
    /// render that laid such work is seen here if it is done (its time from being sent to being seen
    /// done is at least what the GPU took: the GPU is at least that fast).
    fn in_place_most(&mut self, gpu: &Gpu, shown: bool) -> u64 {
        if let Some((index, sent, work)) = self.in_place_sent.take() {
            let now = wgpu::PollType::Wait {
                submission_index: Some(index.clone()),
                timeout: Some(std::time::Duration::ZERO),
            };
            if crate::poll(&gpu.device, now).is_ok() {
                let rate = work as f64 / (sent.elapsed().as_secs_f64() * 1000.0).max(0.5);
                self.in_place_rate = Some(self.in_place_rate.map_or(rate, |r| (r * 0.9).max(rate)));
            } else {
                self.in_place_sent = Some((index, sent, work));
            }
        }
        match self.in_place_rate {
            Some(rate) if shown && self.in_place_paced => ((rate * IN_PLACE_FRAME_MS) as u64).max(IN_PLACE_LEAST),
            _ => u64::MAX,
        }
    }

    /// The most work of a stroke laid again a render that shows the canvas lays (see
    /// [`RELAY_GPU_MS`]): none set while the GPU keeps up with what [`RELAY_AT_ONCE`] records, else
    /// the last such render's share scaled to what the GPU gets through in that while after it is
    /// sent, [`RELAY_LEAST`] at least. The last render that laid such work is seen here if it is
    /// done: its time from being sent to being seen done is at least what the GPU took after it
    /// was sent (frames laying it come one after another, so it is seen done soon after).
    fn relay_most(&mut self, gpu: &Gpu) -> u64 {
        if let Some((index, sent, work)) = self.relay_sent.take() {
            let now = wgpu::PollType::Wait {
                submission_index: Some(index.clone()),
                timeout: Some(std::time::Duration::ZERO),
            };
            if crate::poll(&gpu.device, now).is_ok() {
                self.relay_budget = relay_budget(work, sent.elapsed().as_secs_f64() * 1000.0);
            } else {
                self.relay_sent = Some((index, sent, work));
            }
        }
        if self.relay_paced { self.relay_budget } else { u64::MAX }
    }

    /// Whether a stroke laid again as it ends is held to what the GPU gets through (see
    /// [`RELAY_GPU_MS`]), its work sent as it is recorded (see [`RELAY_SEND_EVERY`]), else laid for
    /// [`RELAY_AT_ONCE`] of recording a render and sent at its end, as by default: for tests and
    /// benches comparing the two. (On a PC's GPU it kept the slowest frames of a big brush's end a
    /// quarter shorter, but each frame's own work made the end take up to twice as long in all on
    /// OpenGL: it waits for a tablet's GPU to be measured.)
    #[doc(hidden)]
    pub fn set_relay_paced(&mut self, on: bool) {
        self.relay_paced = on;
    }

    /// Whether paint laid in place is laid only as fast as the GPU gets through it (see
    /// [`IN_PLACE_FRAME_MS`]): for tests comparing it with all of it laid in each render.
    #[doc(hidden)]
    pub fn set_in_place_paced(&mut self, on: bool) {
        self.in_place_paced = on;
    }

    /// The most stamps one buffer of this device holds.
    fn stamps_in_a_buffer(device: &wgpu::Device) -> u64 {
        (device.limits().max_buffer_size / size_of::<StampInstance>() as u64).max(1)
    }

    /// How many compute dispatches smudges, paint laid in place and stamps laid by their rule have
    /// recorded: for tests.
    #[doc(hidden)]
    pub fn compute_dispatches(&self) -> u64 {
        self.dispatched.load(Ordering::Relaxed)
    }

    /// Lays wet paint and paint laid in place a stamp a dispatch (or fragment pass), as before a
    /// pass's stamps went down in runs at once: for tests, which compare the two.
    #[doc(hidden)]
    pub fn lay_stamp_by_stamp(&mut self, on: bool) {
        self.stamp_by_stamp = on;
    }

    /// How many windows smudges and paint laid in place have been laid in (see `smudge.rs`): for
    /// tests.
    #[doc(hidden)]
    pub fn smudge_windows(&self) -> u64 {
        self.windows_laid
    }

    /// How many pieces of work were sent early, there being too much for one: for tests.
    #[doc(hidden)]
    pub fn pieces_sent(&self) -> u64 {
        self.pieces_sent
    }

    /// How many bytes of the selection's coverage have been sent to the GPU: for tests.
    #[doc(hidden)]
    pub fn selection_bytes_sent(&self) -> u64 {
        self.selection_sent
    }

    /// Paces the canvas's work on the GPU (`on`): pieces of no more than [`PACED_WORK`], each
    /// waited for before the one after it is sent (so the next is made ready while the GPU works
    /// through it), and a render's all waited for by its end. For a canvas drawn on a thread of its
    /// own beside the window's frames (a brush's sample stroke): a frame then never queues behind
    /// more than two short pieces of its work, and no piece runs long enough for a driver to stop
    /// it. What is laid is the same but for a level here and there where pieces meet, as with any
    /// stroke sent in pieces; the pieces, and so what they lay, are the same each time.
    pub fn pace(&mut self, on: bool) {
        self.paced = on;
        self.work_at_once = if on { PACED_WORK } else { WORK_AT_ONCE };
    }

    /// A paced canvas's pieces each waited for as soon as it is sent (`on`), as they were before
    /// the next was made ready meanwhile: for tests comparing the two.
    #[doc(hidden)]
    pub fn pace_each_piece(&mut self, on: bool) {
        self.paced_each = on;
    }

    /// The longest a paced piece of work took on the GPU, from being sent to being done, since
    /// last asked (see [`Canvas::pace`]).
    pub fn take_paced_longest(&mut self) -> std::time::Duration {
        std::mem::take(&mut self.paced_longest)
    }

    /// A paced canvas's piece of work sent as `index` at `sent` (see [`Canvas::pace`]): the piece
    /// before it is waited for, this one left to the GPU while the next is made ready (`last`: the
    /// render's last, waited for at once, and so all before it).
    fn wait_if_paced(&mut self, gpu: &Gpu, index: wgpu::SubmissionIndex, sent: std::time::Instant, last: bool) {
        if !self.paced {
            return;
        }
        let before = self.paced_in_flight.replace((index, sent));
        let waited = if last || self.paced_each { self.paced_in_flight.take() } else { before };
        let Some((index, sent)) = waited else { return };
        let wait = wgpu::PollType::Wait { submission_index: Some(index), timeout: Some(PACED_WAIT_MOST) };
        if let Err(e) = crate::poll(&gpu.device, wait) {
            log::warn!("waiting for a paced piece of work: {e}");
        }
        self.paced_longest = self.paced_longest.max(sent.elapsed());
    }

    /// What the undo and redo history's pixels take on the GPU, bytes.
    pub fn history_bytes(&self) -> u64 {
        self.undo.iter().chain(&self.redo).map(Step::bytes).sum()
    }

    /// The most the undo history's pixels may take (see [`MAX_UNDO_BYTES`]).
    pub fn history_most(&self) -> u64 {
        if self.resident_budget == 0 {
            MAX_UNDO_BYTES
        } else {
            (self.resident_budget / 2).clamp(LEAST_UNDO_BYTES, MAX_UNDO_BYTES)
        }
    }

    /// What the undo history's pixels kept compressed off the GPU take, bytes.
    pub fn history_packed_bytes(&self) -> u64 {
        self.undo.iter().chain(&self.redo).map(Step::packed_bytes).sum()
    }

    /// Whether the device has little memory (see [`LOW_MEMORY_BUDGET`]).
    fn low_memory(&self) -> bool {
        self.resident_budget != 0 && self.resident_budget <= LOW_MEMORY_BUDGET
    }

    /// Keeps the newest undo steps whose pixels come to `bytes` on the GPU (two at least), the
    /// rest packed on a device of little memory: for tests. None: as the device's room has it.
    #[doc(hidden)]
    pub fn keep_recent_history(&mut self, bytes: Option<u64>) {
        self.recent_history = bytes;
    }

    /// On a device of little memory, keeps the history's older steps' pixels compressed off the
    /// GPU, a lot at a time: read back (the copies queued now, the waiting and compressing on a
    /// thread of its own), then put in place of their textures in a later render. The newest
    /// steps stay on the GPU (see [`RECENT_HISTORY_SHARE`]), so undoing and redoing them is as
    /// quick as ever; an older one is uploaded again as it is undone (see [`Canvas::unpacked`]).
    /// Nothing new is started while an edit is under way.
    fn pack_history(&mut self, gpu: &Gpu) {
        if let Some(packing) = self.packing.take() {
            match packing.done.try_recv() {
                Ok(packed) => self.take_packed(packing, packed),
                Err(mpsc::TryRecvError::Empty) => {
                    self.packing = Some(packing);
                    return;
                }
                // the thread stopped: the textures stay as they are
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        }
        let busy = self.active.is_some()
            || self.held.is_some()
            || self.smudge.is_some()
            || self.transforming.is_some()
            || self.liquify.is_some();
        if !self.low_memory() || busy {
            return;
        }
        // the newest steps that fit the room kept for them stay
        let recent = self.recent_history.unwrap_or(self.history_most() / RECENT_HISTORY_SHARE);
        let mut kept = 0u64;
        let mut older = self.undo.len();
        for (n, step) in self.undo.iter().rev().enumerate() {
            if n >= RECENT_STEPS && kept + step.bytes() > recent {
                break;
            }
            kept += step.bytes();
            older -= 1;
        }
        // the oldest of the rest on the GPU, up to a lot's worth
        let mut lot: Vec<wgpu::Texture> = Vec::new();
        let mut regions = Vec::new();
        let mut bytes = 0u64;
        'steps: for step in self.undo.get(..older).unwrap_or_default() {
            for s in &step.pixels {
                let Held::Texture(texture) = &s.pixels else { continue };
                if !lot.is_empty() && (bytes + s.bytes() > PACK_AT_ONCE || lot.len() >= PACK_MOST_READS) {
                    break 'steps;
                }
                bytes += s.bytes();
                regions.push((texture.clone(), IRect::from_size(s.rect.width(), s.rect.height())));
                lot.push(texture.clone());
            }
        }
        if lot.is_empty() {
            return;
        }
        if self.packer.is_none() {
            self.packer = packer(gpu);
        }
        let (sent, done) = mpsc::channel();
        match self.packer.as_ref().map(|packer| packer.send((regions, sent))) {
            Some(Ok(())) => self.packing = Some(Packing { textures: lot, generation: self.history_generation, done }),
            // its thread gone: another made next time
            _ => self.packer = None,
        }
    }

    /// Puts what `packing` compressed in place of the textures it read, where the history still
    /// has them as they were read; the textures let go (those the canvas's size kept as spares).
    fn take_packed(&mut self, packing: Packing, packed: Vec<Option<Vec<u8>>>) {
        if packing.generation != self.history_generation {
            return;
        }
        let mut gone = Vec::new();
        for (texture, bytes) in packing.textures.iter().zip(packed) {
            let Some(bytes) = bytes else { continue };
            let held = self.undo.iter_mut().flat_map(|s| s.pixels.iter_mut()).find(|s| s.texture() == Some(texture));
            if let Some(s) = held
                && let Held::Texture(old) = std::mem::replace(&mut s.pixels, Held::Packed(bytes))
            {
                gone.push(old);
            }
        }
        drop(packing);
        for texture in gone {
            self.keep_spare(texture);
        }
    }

    /// Packs what there is of the history to pack now, waiting for each lot (see
    /// [`Canvas::pack_history`]): for tests and measuring.
    #[doc(hidden)]
    pub fn pack_history_now(&mut self, gpu: &Gpu) {
        for _ in 0..10_000 {
            self.pack_history(gpu);
            let Some(packing) = self.packing.take() else { return };
            match packing.done.recv() {
                Ok(packed) => self.take_packed(packing, packed),
                Err(_) => return,
            }
        }
    }

    /// `step` with any of its pixels kept compressed (see [`Canvas::pack_history`]) back in
    /// textures, uploaded in `encoder` before what is recorded after: the upload buffers go in
    /// `uploaded`, to be given back once it is sent.
    fn unpacked(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        mut step: Step,
        uploaded: &mut Vec<wgpu::Buffer>,
    ) -> Step {
        for s in &mut step.pixels {
            let Held::Packed(bytes) = &s.pixels else { continue };
            let (w, h) = (s.rect.width(), s.rect.height());
            let size = w as usize * h as usize * 4;
            let Some(rows) = procraft_engine::applz4::decode(bytes, size).filter(|r| r.len() == size) else {
                log::error!("an undo step's kept pixels are damaged");
                continue;
            };
            // a whole layer's into a texture the canvas's size, as it was kept, else the region's
            let texture = if s.rect == self.full() {
                self.take_spare().unwrap_or_else(|| texture(device, "undo", self.width, self.height, LAYER_FORMAT))
            } else {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("undo"),
                    size: extent(w, h),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: LAYER_FORMAT,
                    usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            uploaded.extend(self.upload(device, encoder, &texture, IRect::from_size(w, h), &rows, 0, w as usize * 4));
            s.pixels = Held::Texture(texture);
        }
        step
    }

    /// Drops the open stroke.
    pub fn cancel_stroke(&mut self) {
        self.prediction.clear();
        self.laid = None;
        self.laid_second = None;
        self.tip = None;
        if let Some(active) = self.active.take()
            && !self.measuring
        {
            self.dirty = self.dirty.union(active.bounds);
            self.ops.push(Op::Cancel);
        }
    }

    /// Undoes the last step; a structural step puts the document back during the next render.
    pub fn undo(&mut self) {
        self.end_stroke();
        self.ops.push(Op::Undo);
    }

    pub fn redo(&mut self) {
        self.end_stroke();
        self.ops.push(Op::Redo);
    }

    pub fn clear_layer(&mut self, layer: LayerId) {
        self.end_stroke();
        self.ops.push(Op::Clear(layer, None));
    }

    /// Inverts a layer's colours within `rect` (where it is painted), as one undo step; on the
    /// GPU, nothing read back.
    pub fn invert_layer(&mut self, layer: LayerId, rect: IRect) {
        self.end_stroke();
        self.ops.push(Op::Invert(layer, rect));
    }

    /// Fills a layer all over with the opaque colour `rgb`, as one undo step; on the GPU, nothing
    /// sent.
    pub fn fill_layer(&mut self, layer: LayerId, rgb: [u8; 3]) {
        self.end_stroke();
        self.ops.push(Op::Fill(layer, rgb));
    }

    /// Clears a layer painted only within `painted` (as [`Canvas::painted_boxes`] finds), the undo
    /// step keeping only that.
    pub fn clear_layer_within(&mut self, layer: LayerId, painted: IRect) {
        self.end_stroke();
        self.ops.push(Op::Clear(layer, Some(painted)));
    }

    /// Replaces a layer's pixels (premultiplied RGBA8, the canvas's size) as one undo step; pixels
    /// of the wrong size are ignored.
    pub fn write_layer(&mut self, layer: LayerId, pixels: Vec<u8>) {
        self.write_layers(vec![(layer, pixels)]);
    }

    /// Replaces a layer's pixels with no undo step; a picture of the wrong size is left out.
    pub fn put_layer(&mut self, layer: LayerId, pixels: Vec<u8>) {
        if pixels.len() == self.width as usize * self.height as usize * 4 {
            self.ops.push(Op::Put(layer, pixels));
            self.invalidate();
        }
    }

    /// Replaces the rectangle of a layer's pixels at (`x`, `y`), `width` x `height` (`pixels` its
    /// RGBA8, row by row) with no undo step, as [`Canvas::put_layer`] does the whole of it. Left
    /// out if it isn't on the canvas or `pixels` isn't its size. Only that rectangle composites
    /// again, around the pictures of the rest when the layer is the one worked on (text typed, a
    /// fill dragged).
    pub fn put_layer_region(&mut self, layer: LayerId, x: u32, y: u32, width: u32, height: u32, pixels: Vec<u8>) {
        let on = width > 0
            && height > 0
            && x.checked_add(width).is_some_and(|r| r <= self.width)
            && y.checked_add(height).is_some_and(|b| b <= self.height);
        if on && pixels.len() == width as usize * height as usize * 4 {
            self.ops.push(Op::PutRegion { layer, x, y, width, height, pixels });
        }
    }

    /// Sets a layer's pixels aside, for an edit made of many changes (with [`Canvas::put_layer`])
    /// that ends with [`Canvas::release_layer`].
    pub fn hold_layer(&mut self, layer: LayerId) {
        self.end_stroke();
        self.ops.push(Op::Hold(layer));
    }

    /// Sets a layer's pixels aside as [`Canvas::hold_layer`] does, for an edit made of strokes and
    /// clearing (laying a layer's strokes again, say): until [`Canvas::release_layer`], what changes
    /// it makes no undo step of its own, so the edit keeps one copy of the layer, not one for each.
    pub fn hold_layer_quietly(&mut self, layer: LayerId) {
        self.hold_layer(layer);
        self.ops.push(Op::HoldQuietly);
    }

    /// Ends a held edit: `keep` makes it one undo step back to the held pixels and `before` (the
    /// document as the edit began); otherwise the held pixels are put back.
    pub fn release_layer(&mut self, keep: bool, before: Option<Document>) {
        self.ops.push(Op::Release { keep, before: before.map(Box::new) });
        self.invalidate();
    }

    /// Keeps the composite inside `rect` as it is now (as the screen shows it while traced; copied
    /// at once, before any work still queued), to show over the canvas but for a hole given each
    /// frame ([`Canvas::veil_hole`]),
    /// until [`Canvas::veil_end`]: a change queued after this then shows only through the hole.
    /// Kept at `scale` target pixels to a canvas pixel where that is under one (box-filtered), so
    /// a large canvas zoomed out keeps no more than the screen shows. A veil already kept goes;
    /// nothing is kept for a rectangle off the canvas.
    pub fn veil_begin(&mut self, gpu: &Gpu, rect: IRect, scale: f32) {
        self.veil = None;
        let rect = rect.intersect(self.full());
        if rect.is_empty() {
            return;
        }
        let device = &gpu.device;
        let scale = if scale.is_finite() { scale.clamp(1e-3, 1.0) } else { 1.0 };
        let (rw, rh) = (rect.width(), rect.height());
        let fit = |side: u32| ((side as f32 * scale).ceil() as u32).clamp(1, side);
        let (w, h) = (fit(rw), fit(rh));
        let texture = texture(device, "veil", w, h, LAYER_FORMAT);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("veil") });
        let (shown, shown_view) = match &self.trace {
            Some(t) => (&t.texture, &t.view),
            None => (&self.composite, &self.composite_view),
        };
        if (w, h) == (rw, rh) {
            encoder.copy_texture_to_texture(copy_at(shown, rect.x0, rect.y0), copy_at(&texture, 0, 0), extent(rw, rh));
        } else {
            // box-filtered down, as a thumbnail is
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind = sampled_bind(device, &self.pipelines.sampled_layout, shown_view, &self.sampler);
            let mut data = UniformData::default();
            let (cw, ch) = (self.width.max(1) as f32, self.height.max(1) as f32);
            let (fw, fh) = (rw as f32, rh as f32);
            let offset = data.push(&DisplayUniform::new(
                [w as f32, h as f32, fw / w as f32, fh / h as f32],
                [rect.x0 as f32 / cw, rect.y0 as f32 / ch, fw / cw, fh / ch],
                None,
                false,
            ));
            {
                let mut pass = render_pass(&mut encoder, "veil", &view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
                pass.set_pipeline(&self.pipelines.thumb);
                pass.set_bind_group(0, &bind, &[]);
                pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                pass.draw(0..3, 0..1);
            }
            self.write_uniforms(gpu, &data);
        }
        gpu.queue.submit([encoder.finish()]);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let crisp_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("veil crisp"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let layout = &self.pipelines.sampled_layout;
        let bind = sampled_bind(device, layout, &view, &self.sampler);
        let crisp = sampled_bind(device, layout, &view, &crisp_sampler);
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("veil"),
            size: size_of::<VeilUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("veil"),
            layout: &self.pipelines.veil_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() }],
        });
        self.veil = Some(Veil { rect, _texture: texture, bind, crisp, uniform, uniform_bind, hole: Vec::new() });
    }

    /// The veil's hole from now on: a closed outline in canvas pixels, its first
    /// [`VEIL_POINTS`] points (fewer than three: no hole). Where the hole is the canvas shows as
    /// it is now.
    pub fn veil_hole(&mut self, hole: &[[f32; 2]]) {
        if let Some(veil) = self.veil.as_mut() {
            veil.hole.clear();
            veil.hole.extend(hole.iter().take(VEIL_POINTS).filter(|p| p[0].is_finite() && p[1].is_finite()));
        }
    }

    /// The veil goes: the canvas shows as it is.
    pub fn veil_end(&mut self) {
        self.veil = None;
    }

    /// The rectangle a veil is kept for, while there is one.
    pub fn veil_rect(&self) -> Option<IRect> {
        self.veil.as_ref().map(|v| v.rect)
    }

    /// Replaces a layer's pixels inside `rect` with `part` (premultiplied RGBA8, the rectangle's
    /// rows) as one undo step keeping only that part. Left out if `rect` isn't wholly on the
    /// canvas or `part` isn't its size.
    pub fn write_layer_part(&mut self, layer: LayerId, rect: IRect, part: Vec<u8>) {
        let fits = !rect.is_empty() && rect.intersect(self.full()) == rect;
        if !fits || part.len() != rect.width() as usize * rect.height() as usize * 4 {
            return;
        }
        self.end_stroke();
        self.ops.push(Op::Write { layers: vec![(layer, rect, part)], before: None });
    }

    /// Mirrors `layers`, left to right (`horizontal`) or top to bottom, as one undo step; on the
    /// GPU, nothing read back.
    pub fn flip_layers(&mut self, layers: Vec<LayerId>, horizontal: bool) {
        self.end_stroke();
        self.ops.push(Op::Flip { layers, horizontal, before: None });
    }

    /// [`Canvas::flip_layers`], changing the document together: one undo step back to the layers
    /// as they were and to `before` (the document as it was).
    pub fn flip_layers_and_document(&mut self, layers: Vec<LayerId>, horizontal: bool, before: Document) {
        self.end_stroke();
        self.ops.push(Op::Flip { layers, horizontal, before: Some(Box::new(before)) });
        self.invalidate();
    }

    /// Replaces several layers' pixels at once, as one undo step; pictures of the wrong size are
    /// left out.
    pub fn write_layers(&mut self, layers: Vec<(LayerId, Vec<u8>)>) {
        let (size, full) = (self.width as usize * self.height as usize * 4, self.full());
        let layers: Vec<(LayerId, IRect, Vec<u8>)> =
            layers.into_iter().filter(|(_, p)| p.len() == size).map(|(id, p)| (id, full, p)).collect();
        if !layers.is_empty() {
            self.end_stroke();
            self.ops.push(Op::Write { layers, before: None });
        }
    }

    /// Replaces a rectangle of several layers' pixels (premultiplied RGBA8, the rectangle's rows),
    /// the rest of each as it was, and changes the document together, as one undo step back to
    /// the pixels and to `before` (the document as it was); parts that don't fit their rectangle,
    /// or the canvas, are left out.
    pub fn write_layer_parts_and_document(&mut self, layers: Vec<(LayerId, IRect, Vec<u8>)>, before: Document) {
        let full = self.full();
        let fits = |rect: &IRect, part: &[u8]| {
            !rect.is_empty()
                && rect.intersect(full) == *rect
                && part.len() == rect.width() as usize * rect.height() as usize * 4
        };
        let layers: Vec<(LayerId, IRect, Vec<u8>)> = layers.into_iter().filter(|(_, r, p)| fits(r, p)).collect();
        self.end_stroke();
        self.ops.push(Op::Write { layers, before: Some(Box::new(before)) });
        self.invalidate();
    }

    /// Clears a layer without recording it (for scratch canvases such as brush previews).
    pub fn wipe_layer(&mut self, layer: LayerId) {
        self.end_stroke();
        self.ops.push(Op::Wipe(layer));
    }

    /// Drops the undo history (scratch canvases).
    pub fn forget_history(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Drops the steps (to undo and to redo) that change the document's layers, keeping those
    /// that only put pixels back: the document now follows another's layers (a model's channels
    /// share theirs), which its own such steps would undo and redo out of step with.
    pub fn forget_document_steps(&mut self) {
        self.undo.retain(|s| s.doc.is_none());
        self.redo.retain(|s| s.doc.is_none());
    }

    /// An undo step that changes nothing here, named `name`: a change kept outside the canvas
    /// (which of a model's channels is painted), which its owner follows as the step is undone
    /// and redone.
    pub fn record_outside_change(&mut self, name: &str) {
        self.end_stroke();
        self.ops.push(Op::OutsideChange(name.to_owned()));
    }

    /// The document was changed (layers added, removed, reordered, their settings...): `before`
    /// is how it was, for undo.
    pub fn record_document(&mut self, before: Document) {
        self.end_stroke();
        self.ops.push(Op::Record(Box::new(before)));
        self.invalidate();
    }

    /// `to` (already in the document) was made as a copy of `from`; `before` is the document
    /// without it.
    pub fn duplicate_layer(&mut self, from: LayerId, to: LayerId, before: Document) {
        self.duplicate_layers(vec![(from, to)], before);
    }

    /// Layers (already in the document) were made as copies, each pair (from, to), as one undo
    /// step; `before` is the document without them.
    pub fn duplicate_layers(&mut self, pairs: Vec<(LayerId, LayerId)>, before: Document) {
        self.end_stroke();
        self.ops.push(Op::Duplicate { pairs, before: Box::new(before) });
        self.invalidate();
    }

    /// Blends `upper` into `lower`; the caller removes `upper` from the document once this is
    /// queued (`before` is the document with it). `within`: where `upper` is painted, if known
    /// (the undo step keeps only that much of `lower`).
    pub fn merge_down(&mut self, upper: LayerId, lower: LayerId, before: Document, within: Option<IRect>) {
        self.merge_down_with_masks(upper, lower, Vec::new(), false, before, within);
    }

    /// [`Canvas::merge_down`], each of `masks` (`upper` or `lower`, and its mask) applied to its
    /// layer first in the same undo step, and with `drop_lower` (it is hidden: only what shows is
    /// kept) `lower`'s own pixels let go first; the caller removes the masks with `upper`.
    pub fn merge_down_with_masks(
        &mut self,
        upper: LayerId,
        lower: LayerId,
        masks: Vec<(LayerId, LayerId)>,
        drop_lower: bool,
        before: Document,
        within: Option<IRect>,
    ) {
        self.end_stroke();
        self.ops.push(Op::MergeDown { upper, lower, before: Box::new(before), within, masks, drop_lower });
        self.invalidate();
    }

    /// Layer `layer` takes on its mask `mask` (shown as much as the mask is light) as one undo
    /// step; the caller removes the mask once this is queued (`before` is the document with it).
    pub fn apply_mask(&mut self, layer: LayerId, mask: LayerId, before: Document) {
        self.end_stroke();
        self.ops.push(Op::ApplyMask { layer, mask, before: Box::new(before) });
        self.invalidate();
    }

    /// Blends `uppers` (bottom first: layers, or groups composited first) into `lower` in turn as
    /// one undo step; the caller removes them from the document once this is queued (`before` is
    /// the document with them).
    /// `within`: where they are painted, if known (the undo step keeps only that much of `lower`).
    pub fn merge_layers(&mut self, uppers: Vec<LayerId>, lower: LayerId, before: Document, within: Option<IRect>) {
        self.merge_layers_with_masks(uppers, lower, Vec::new(), false, before, within);
    }

    /// [`Canvas::merge_layers`], each of `masks` (`lower` or one of `uppers`, and its mask)
    /// applied to its layer first in the same undo step, and with `drop_lower` (it is hidden)
    /// `lower`'s own pixels let go first; the caller removes the masks too.
    pub fn merge_layers_with_masks(
        &mut self,
        uppers: Vec<LayerId>,
        lower: LayerId,
        masks: Vec<(LayerId, LayerId)>,
        drop_lower: bool,
        before: Document,
        within: Option<IRect>,
    ) {
        self.end_stroke();
        self.ops.push(Op::MergeMany { uppers, lower, before: Box::new(before), within, masks, drop_lower });
        self.invalidate();
    }

    /// Draws group `group` into `into`, a new layer already in the document. `before` is the
    /// document with the group; the caller changes the document once this is queued.
    pub fn flatten_group(&mut self, group: LayerId, into: LayerId, before: Document) {
        self.end_stroke();
        self.ops.push(Op::Flatten { group, into, before: Box::new(before) });
        self.invalidate();
    }

    /// Recomposite everything next frame (after a change to visibility, opacity, order...).
    /// Whether the composite is made around pictures of the top level's items that aren't being
    /// worked on, kept until something changes them, so that only the items worked on composite
    /// each time (and the others' layers needn't be at hand): for artworks of more layers than
    /// fit at once. Off, every layer composites every time.
    pub fn set_cache_composites(&mut self, on: bool) {
        self.cache_composites = on;
        self.let_go_caches(true);
        if !on {
            self.spare_caches = None;
        }
    }

    /// Lets the caches go (and any remake of them, with `remake`), their textures kept for the
    /// next.
    fn let_go_caches(&mut self, remake: bool) {
        let remade = if remake { self.remake.take().map(|r| r.caches) } else { None };
        if let Some(c) = self.caches.take().or(remade) {
            self.spare_caches = Some(c);
        }
    }

    /// Whether the canvas is still remaking its caches (a little each render): it wants another
    /// render soon, and the composite shows as it was until then.
    pub fn busy(&self) -> bool {
        self.remake.is_some()
    }

    /// Renders until the caches are remade, so the composite is the picture as it is (to read it
    /// back: a save's, an export's).
    pub fn render_finished(&mut self, gpu: &Gpu, doc: &mut Document) {
        self.render(gpu, doc, None);
        // each render remakes at least one item, so this ends well before the bound
        for _ in 0..100_000 {
            if !self.busy() {
                break;
            }
            self.render(gpu, doc, None);
        }
    }

    /// Whether the canvas has work that more renders do (caches being remade, layers being
    /// parked, the history's pixels being packed): it wants another render soon.
    pub fn wants_render(&self) -> bool {
        self.busy() || self.parking_left || self.packing.is_some() || self.relaying || self.catching_up
    }

    /// How the last remake of the caches went (none made yet).
    pub fn last_remake(&self) -> Option<RemakeStats> {
        self.last_remake
    }

    /// Whether the composite is being made around pictures of what isn't worked on.
    pub fn composites_cached(&self) -> bool {
        self.caches.is_some()
    }

    /// Whether a smudge stroke couldn't be begun, or couldn't go on, since this was last asked (what
    /// it takes couldn't be made on the GPU: past its memory), once.
    pub fn take_smudge_refused(&mut self) -> bool {
        std::mem::take(&mut self.smudge_untold)
    }

    /// What the layers' textures and the history may take, in bytes: past it, the layers needed
    /// least lately that aren't being worked on are parked (kept compressed off the GPU, and the
    /// composite made around pictures of them) until needed again. 0 keeps every layer on the GPU.
    pub fn set_resident_budget(&mut self, bytes: u64) {
        self.resident_budget = bytes;
        self.set_cache_composites(bytes > 0);
    }

    /// What was set with [`Canvas::set_resident_budget`].
    pub fn resident_budget(&self) -> u64 {
        self.resident_budget
    }

    /// A parked layer's small pictures, if they are big enough for a thumbnail `max_side` across.
    fn parked_pictures(&self, id: LayerId, max_side: u32) -> Option<&Pictures> {
        if self.layers.contains_key(&id) || max_side > PARKED_PICTURE_SIDE {
            return None;
        }
        self.pictures.get(&id)
    }

    /// The layers whose pixels changed since [`Canvas::take_changed`] was last done, as they are
    /// (a save reading ahead of its snapshot looks at them without taking them).
    pub fn changed(&self) -> &HashSet<LayerId> {
        &self.changed
    }

    /// The layers whose pixels changed since this was last done (by painting, undo, uploads and
    /// every other change), forgotten here: a save reads only these.
    pub fn take_changed(&mut self) -> HashSet<LayerId> {
        std::mem::take(&mut self.changed)
    }

    /// Layer `id`'s pixels are changing: counted for the next save, and given a new version.
    fn touched(&mut self, id: LayerId) {
        self.changed.insert(id);
        self.version += 1;
        self.versions.insert(id, self.version);
    }

    /// Layer `id`'s pixels' version as of the last render: it is new whenever they may have
    /// changed (painting, undo, uploads, every other change), so a thumbnail of the same version
    /// is still right.
    pub fn layer_version(&self, id: LayerId) -> u64 {
        self.versions.get(&id).copied().unwrap_or(0)
    }

    /// Layers to count as changed again (a save of them that failed).
    pub fn mark_changed(&mut self, ids: impl IntoIterator<Item = LayerId>) {
        self.changed.extend(ids);
    }

    /// How many layers are parked (kept compressed, without a texture).
    pub fn parked_layers(&self) -> usize {
        self.parked.keys().filter(|id| !self.layers.contains_key(*id)).count()
    }

    /// Gives layer `id` its texture again from its compressed pixels, if it is parked; whether
    /// it has one now. Its pixels go up before any work recorded in this render.
    fn restore(&mut self, gpu: &Gpu, id: LayerId) -> bool {
        if self.layers.contains_key(&id) {
            return true;
        }
        let Some((painted, rows)) = self.parked.get(&id).and_then(|p| Some((p.rect, p.rows()?))) else {
            return false;
        };
        let texture = texture(&gpu.device, "layer", self.width, self.height, LAYER_FORMAT);
        // only where it is painted (a new texture is clear): nothing at all for an empty layer
        if let Some(b) = painted {
            self.upload_now(gpu, &texture, b, &rows, 0, b.width() as usize * 4);
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.layers.insert(id, LayerGpu { texture, view });
        true
    }

    /// Where an item's layers are painted, as far as is known (the whole canvas for a layer
    /// with a texture of its own; empty if every one is parked and empty).
    fn painted(&self, layers: &[LayerId]) -> IRect {
        layers.iter().fold(IRect::EMPTY, |r, id| {
            match self.pictures.get(id).filter(|_| !self.layers.contains_key(id)) {
                Some(p) => p.bounds.map_or(r, |b| r.union(b)),
                None => self.full(),
            }
        })
    }

    /// Every layer in `ids` given its texture again; those about to be written lose their
    /// compressed copies.
    fn restore_all(&mut self, gpu: &Gpu, ids: impl IntoIterator<Item = LayerId>, written: bool) {
        for (n, id) in ids.into_iter().enumerate() {
            let restored = !self.layers.contains_key(&id) && self.restore(gpu, id);
            if written {
                self.parked.remove(&id);
                self.pictures.remove(&id);
                self.touched(id);
            }
            self.needed_at.insert(id, self.renders);
            // the staged pixels sent on now and then, so many in a row don't pile up
            if restored && n % 8 == 7 {
                gpu.queue.submit(std::iter::empty());
            }
        }
    }

    /// The layers the queued work reads and those it writes (which need their textures and lose
    /// their compressed copies).
    fn ops_layers(&self) -> (Vec<LayerId>, Vec<LayerId>) {
        let (mut read, mut written) = (Vec::new(), Vec::new());
        let contents = |d: &Document, id: LayerId| -> Vec<LayerId> {
            if d.layer(id).is_some_and(|l| l.kind == LayerKind::Group) { d.contents(id) } else { vec![id] }
        };
        for op in &self.ops {
            match op {
                Op::Commit(s) => written.push(s.layer),
                Op::Clear(id, _)
                | Op::Invert(id, _)
                | Op::Fill(id, _)
                | Op::Wipe(id)
                | Op::TransformBegin(id)
                | Op::TransformAlso(id)
                | Op::Put(id, _)
                | Op::PutRegion { layer: id, .. }
                | Op::RedrawFrom { layer: id, .. }
                | Op::Over { layer: id, .. }
                | Op::Hold(id) => written.push(*id),
                Op::Write { layers, .. } => written.extend(layers.iter().map(|(id, ..)| *id)),
                Op::Flip { layers, .. } => written.extend(self.with_planes(layers)),
                Op::Duplicate { pairs, .. } => {
                    read.extend(pairs.iter().map(|(from, _)| *from));
                    written.extend(pairs.iter().map(|(_, to)| *to));
                }
                Op::MergeDown { upper, lower, before, masks, .. } => {
                    read.extend(contents(before, *upper));
                    read.extend(masks.iter().map(|(_, m)| *m));
                    written.extend(masks.iter().map(|(l, _)| *l));
                    written.push(*lower);
                }
                Op::MergeMany { uppers, lower, before, masks, .. } => {
                    read.extend(uppers.iter().flat_map(|u| contents(before, *u)));
                    read.extend(masks.iter().map(|(_, m)| *m));
                    written.extend(masks.iter().map(|(l, _)| *l));
                    written.push(*lower);
                }
                Op::ApplyMask { layer, mask, .. } => {
                    read.extend([*layer, *mask]);
                    written.push(*layer);
                }
                Op::Flatten { group, into, before, .. } => {
                    read.extend(before.contents(*group));
                    written.push(*into);
                }
                Op::Release { .. } => written.extend(self.held.as_ref().map(|h| h.layer)),
                _ => {}
            }
        }
        written.extend(self.active.map(|a| a.layer));
        // a stroke into a store and a transform (as far as it moves them) write its planes too
        let moved = self.ops.iter().filter_map(|op| match op {
            Op::TransformBegin(id) | Op::TransformAlso(id) => Some(*id),
            _ => None,
        });
        let planes: Vec<LayerId> = self.active.map(|a| a.layer).into_iter().chain(moved).collect();
        written.extend(self.with_planes(&planes).into_iter().skip(planes.len()));
        (read, written)
    }

    /// Parks the layers needed least lately until the textures fit the budget, keeping those
    /// worked on (and what they are clipped to); none while the composite isn't made around
    /// pictures of the others.
    fn park_extra(&mut self, gpu: &Gpu, doc: &Document) {
        self.parking_left = false;
        let most = self.most_resident();
        if self.resident_budget == 0 || self.layers.len() <= most {
            return;
        }
        let mut keep = match (&self.caches, self.shown_frames(doc)) {
            (Some(c), _) => {
                let mut keep = c.live_layers.clone();
                keep.extend(c.live.first().into_iter().flat_map(|first| clip_base_and_mask(doc, *first)));
                keep
            }
            // the frames shown, while Animation Assist is on
            (None, Some(shown)) => shown,
            (None, None) => return,
        };
        keep.extend(self.active.map(|a| a.layer));
        keep.extend(self.active.and_then(|a| self.stores.get(&a.layer)).into_iter().flat_map(|s| s.planes.clone()));
        keep.extend(self.held.as_ref().map(|h| h.layer));
        let mut gone: Vec<LayerId> = self.layers.keys().filter(|id| !keep.contains(*id)).copied().collect();
        gone.sort_by_key(|id| self.needed_at.get(id).copied().unwrap_or(0));
        // a layer with no compressed copy yet is read back first, the slow part: a few a render
        // (at least one), the rest left for the renders after
        let started = std::time::Instant::now();
        let mut reads = 0;
        for id in gone {
            if self.layers.len() <= most {
                break;
            }
            if !self.parked.contains_key(&id) {
                if reads > 0 && (reads >= MOST_PARK_READS || started.elapsed() >= PARK_SLICE) {
                    self.parking_left = true;
                    break;
                }
                reads += 1;
                let Ok(pixels) = self.read_layer(gpu, id) else { continue };
                let pictures = Pictures::of(&pixels, self.width, self.height);
                self.parked.insert(id, Parked::of(&pixels, self.width, pictures.bounds));
                self.pictures.insert(id, pictures);
            }
            self.layers.remove(&id);
        }
    }

    pub fn invalidate(&mut self) {
        self.let_go_caches(true);
        self.dirty = self.full();
    }

    /// The paper every stroke takes from now on, and the background shows (see [`CanvasPaper`]);
    /// none: none, every stroke laid as it would be without one. A tile not `TEXTURE_SIZE` square
    /// is none.
    pub fn set_paper(&mut self, gpu: &Gpu, paper: Option<&CanvasPaper>) {
        let paper = paper.filter(|p| p.tile.len() == TEXTURE_SIZE * TEXTURE_SIZE);
        if self.paper.as_ref() == paper {
            return;
        }
        if let Some(p) = paper
            && self.paper.as_ref().is_none_or(|was| was.tile != p.tile)
        {
            write_image_levels(gpu, &self.paper_texture, 0, TEXTURE_SIZE as u32, &p.tile);
        }
        self.paper = paper.cloned();
        // the background and what strokes are shown with, again
        self.invalidate();
    }

    /// Trace view: the layers but the current one dimmed by `dim` (0 to 1) on the screen alone.
    /// The screen shows the canvas faded that far toward its background (the paper's colour and
    /// depth too), and the current layer (a mask's layer, while the mask is current) over that as
    /// it is on its own: its opacity, blend mode, mask, clipping and any stroke or fill shown on
    /// it. Not while Animation Assist is on, whose onion skins show the frames round the current
    /// one. What is read, saved, exported, recorded or picked from the canvas is as it is. 0, or
    /// one that isn't a number: none dimmed.
    pub fn set_dim_others(&mut self, dim: f32) {
        self.dim_others = if dim.is_finite() { dim.clamp(0.0, 1.0) } else { 0.0 };
    }

    /// How much the layers but the current one are dimmed on the screen (see
    /// [`Canvas::set_dim_others`]).
    pub fn dim_others(&self) -> f32 {
        self.dim_others
    }

    /// Whether the screen shows the canvas traced now (see [`Canvas::set_dim_others`]): what it
    /// was last rendered with.
    pub fn traced(&self) -> bool {
        self.trace.as_ref().is_some_and(|t| t.shows.is_some())
    }

    /// The dim and the layer shown as it is while the canvas is traced, as `doc` is now.
    fn tracing(&self, doc: &Document) -> Option<(f32, LayerId)> {
        if self.dim_others <= 0.0 || doc.animation.is_some() {
            return None;
        }
        let mut id = doc.current();
        let layer = doc.layer(id)?;
        if layer.kind == LayerKind::Mask {
            id = layer.parent?;
        }
        Some((self.dim_others, id))
    }

    /// Draws what the screen shows while the canvas is traced within `rect` (all of it when what
    /// it traces changed): the background, the composite over it at what the dim leaves, then the
    /// layer shown as it is, if it shows. Lets its picture go while not traced.
    fn draw_trace(
        &mut self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
    ) {
        let Some(shows) = self.tracing(doc) else {
            self.trace = None;
            return;
        };
        let (dim, id) = shows;
        let trace = match self.trace.take() {
            Some(t) => t,
            None => Trace::new(device, &self.pipelines.sampled_layout, self.width, self.height),
        };
        let rect = if trace.shows == Some(shows) { rect.intersect(self.full()) } else { self.full() };
        if !rect.is_empty() {
            {
                let offset = uniforms.push(&self.background_uniform(doc));
                let mut pass = render_pass(encoder, "trace background", &trace.view, wgpu::LoadOp::Load);
                scissor(&mut pass, rect);
                pass.set_pipeline(&self.pipelines.solid);
                pass.set_bind_group(0, &self.stroke_bind, &[]);
                pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                pass.draw(0..3, 0..1);
            }
            let stack = Stack {
                first: (&trace.texture, &trace.view),
                second: Second::OnDemand(&self.composite_second, device),
            };
            let mut current = 0;
            let faded = LayerUniform {
                opacity: 1.0 - dim,
                blend: BlendMode::Normal.id(),
                tint: Look::PLAIN.tint,
                ..Default::default()
            };
            let composite = &self.composite_view;
            let normal = BlendMode::Normal;
            self.draw_onto(
                device,
                encoder,
                uniforms,
                rect,
                composite,
                None,
                &self.stroke_view,
                faded,
                normal,
                &stack,
                &mut current,
            );
            // the layer as it is, if it shows (it and the groups it is in shown, none other alone)
            if let Some(layer) = doc.layer(id).filter(|_| doc.shows(id) && !doc.soloed_out(id)) {
                match layer.kind {
                    LayerKind::Paint => self.composite_layer(
                        device,
                        doc,
                        encoder,
                        uniforms,
                        rect,
                        layer,
                        Look::PLAIN,
                        CLIP_NONE,
                        &stack,
                        &mut current,
                    ),
                    LayerKind::Group if layer.opacity > 0.0 => {
                        if let Some(view) = self.composite_group(device, doc, encoder, uniforms, rect, id) {
                            let uniform = LayerUniform {
                                opacity: layer.opacity.clamp(0.0, 1.0),
                                blend: layer.blend.id(),
                                tint: Look::PLAIN.tint,
                                ..Default::default()
                            };
                            let blank = &self.stroke_view;
                            self.draw_onto(
                                device,
                                encoder,
                                uniforms,
                                rect,
                                view,
                                None,
                                blank,
                                uniform,
                                layer.blend,
                                &stack,
                                &mut current,
                            );
                        }
                    }
                    _ => {}
                }
            }
            stack.settle(encoder, rect, current);
        }
        self.trace = Some(Trace { shows: Some(shows), ..trace });
    }

    /// The paper as a stroke's and the background's uniform take it ([`LayerUniform::paper`]).
    fn paper_look(&self) -> [f32; 4] {
        match &self.paper {
            Some(p) => {
                let tooth = if p.tooth.is_finite() { p.tooth.clamp(0.0, 1.0) } else { 0.0 };
                [p.strength.clamp(0.0, 1.0), p.scale.clamp(0.25, 16.0), p.depth.clamp(0.0, 1.0), tooth]
            }
            None => [0.0, 1.0, 0.0, 0.0],
        }
    }

    /// What draws the background: its colour (the paper's, if it has one) where it shows, with
    /// the paper's depth.
    fn background_uniform(&self, doc: &Document) -> LayerUniform {
        let [r, g, b] = self.paper.as_ref().and_then(|p| p.colour).unwrap_or(doc.background);
        let solid = if doc.background_visible { [r, g, b, 1.0] } else { [0.0; 4] };
        let scaled = self.scaled.map_or([1.0, 0.0, 0.0, 0.0], |([x, y], k)| [k, x, y, 0.0]);
        LayerUniform { opacity: 1.0, solid, scaled, paper: self.paper_look(), ..Default::default() }
    }

    /// The frame Animation Assist is playing, if it is.
    pub fn play_frame(&self) -> Option<usize> {
        self.play_frame
    }

    /// Animation Assist playing: frame `frame` shows alone (none: back to drawing).
    pub fn set_play_frame(&mut self, frame: Option<usize>) {
        if self.play_frame != frame {
            self.play_frame = frame;
            self.invalidate();
        }
    }

    /// Sets the selection: one byte of coverage per canvas pixel, rows top to bottom; none (or a
    /// buffer of the wrong size) selects everything. Painting and erasing keep inside it.
    pub fn set_selection(&mut self, gpu: &Gpu, coverage: Option<&[u8]>) {
        self.put_selection(&gpu.device, &gpu.queue, coverage.map(std::borrow::Cow::Borrowed));
    }

    /// Sets the selection as [`Self::set_selection`] does, as one undo step that puts `before` back
    /// (the coverage it had, or none). Runs what is queued first, so the step falls in order.
    pub fn change_selection(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        coverage: Option<&[u8]>,
        before: Option<Vec<u8>>,
    ) {
        self.render(gpu, doc, None);
        self.push_step(Step {
            made: 0,
            name: None,
            doc: None,
            pixels: Vec::new(),
            selection: Some(before),
            flip: None,
            stores: Vec::new(),
        });
        self.set_selection(gpu, coverage);
    }

    /// Sets the selection as [`Self::change_selection`] does, but as part of step `made` (as
    /// [`Self::undo_step`] numbers it): undoing that step then puts `before` back too, and redoing
    /// it changes the selection again. Runs what is queued first; false, changing nothing, if step
    /// `made` isn't then the last or already changed the selection.
    pub fn change_selection_with_step(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        coverage: Option<&[u8]>,
        before: Option<Vec<u8>>,
        made: u64,
    ) -> bool {
        self.render(gpu, doc, None);
        match self.undo.last_mut() {
            Some(step) if step.made == made && step.selection.is_none() => {
                step.selection = Some(before);
                self.set_selection(gpu, coverage);
                true
            }
            _ => false,
        }
    }

    /// Layer `layer`'s pixels as they are on the GPU, if it has any there.
    pub fn layer_view(&self, layer: LayerId) -> Option<&wgpu::TextureView> {
        self.layers.get(&layer).map(|l| &l.view)
    }

    /// Replaces layer `layer`'s pixels with `source` (premultiplied, the layer's format and the
    /// canvas's size), on the GPU, with no undo step. False if the layer has none there yet.
    pub fn copy_to_layer(&mut self, gpu: &Gpu, layer: LayerId, source: &wgpu::Texture) -> bool {
        let Some(target) = self.layers.get(&layer) else { return false };
        let mut encoder =
            gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("to layer") });
        encoder.copy_texture_to_texture(
            source.as_image_copy(),
            target.texture.as_image_copy(),
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        gpu.queue.submit([encoder.finish()]);
        self.invalidate();
        true
    }

    /// The selection's texture (coverage in its red), or none when nothing is selected.
    pub fn selection_view(&self) -> Option<&wgpu::TextureView> {
        self.selection.as_ref().map(|s| &s.view)
    }

    /// The selection's coverage, one byte a canvas pixel, or none when nothing is selected.
    pub fn selection(&self) -> Option<&[u8]> {
        self.selection.as_ref().map(|s| s.coverage.as_slice())
    }

    fn put_selection(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        coverage: Option<std::borrow::Cow<'_, [u8]>>,
    ) {
        let size = self.width as usize * self.height as usize;
        let coverage = coverage.filter(|c| c.len() == size);
        // a selection already shown takes the new coverage in its own texture (a slider drags it
        // a frame at a time), its bindings as they are; only the rows that changed are sent
        if let (Some(coverage), Some(shown)) = (&coverage, self.selection.as_mut()) {
            let row = (self.width as usize).max(1);
            let differs = |(a, b): (&[u8], &[u8])| a != b;
            let rows = || shown.coverage.chunks(row).zip(coverage.chunks(row));
            let first = rows().position(differs);
            let last = rows().rposition(differs);
            if let (Some(first), Some(last)) = (first, last) {
                let changed = coverage.get(first * row..(last + 1) * row).unwrap_or_default();
                // what it selected before in those rows, and what it selects now
                let before = shown.coverage.get(first * row..(last + 1) * row).unwrap_or_default();
                let rows =
                    coverage_bounds(changed, self.width, first).union(coverage_bounds(before, self.width, first));
                shown.bounds = shown.bounds.union(rows);
                // a fill shown over what is selected follows it
                if self.fill_preview.is_some() {
                    self.dirty = self.dirty.union(rows);
                }
                self.selection_sent = self.selection_sent.saturating_add(changed.len() as u64);
                queue.write_texture(
                    copy_at(&shown.texture, 0, i32::try_from(first).unwrap_or(0)),
                    changed,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(self.width),
                        rows_per_image: Some(u32::try_from(last + 1 - first).unwrap_or(0)),
                    },
                    extent(self.width, u32::try_from(last + 1 - first).unwrap_or(0)),
                );
                if let Some(kept) = shown.coverage.get_mut(first * row..(last + 1) * row) {
                    kept.copy_from_slice(changed);
                }
            }
            return;
        }
        let width = self.width;
        let selection = coverage.map(|coverage| {
            let bounds = coverage_bounds(&coverage, width, 0);
            let texture = coverage_texture(device, queue, (self.width, self.height), &coverage, bounds);
            self.selection_sent = self.selection_sent.saturating_add(u64::from(bounds.height()) * u64::from(width));
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind = sampled_bind(device, &self.pipelines.sampled_layout, &view, &self.sampler);
            SelectionGpu { coverage: coverage.into_owned(), texture, view, bind, bounds }
        });
        // a fill shown over what was selected goes from there, and shows over what is now
        if self.fill_preview.is_some() {
            for s in self.selection.iter().chain(selection.iter()) {
                self.dirty = self.dirty.union(s.bounds);
            }
        }
        self.selection = selection;
        let mask = self.selection.as_ref().map_or(&self.everything, |s| &s.view);
        self.brush_bind = brush_bind(
            device,
            &self.pipelines.brush_layout,
            [&self.shapes_view, &self.grains_view, mask],
            [&self.shape_sampler, &self.grain_sampler],
        );
    }

    /// The 256 entries (RGBA8, 1024 bytes) the curves and gradient map adjustments read: for curves
    /// the red, green and blue curves and the curve for all three; for a gradient map its colours
    /// from dark to light. Other lengths are ignored.
    pub fn set_table(&mut self, gpu: &Gpu, entries: &[u8]) {
        if entries.len() == 1024 {
            gpu.queue.write_texture(
                copy_at(&self.table, 0, 0),
                entries,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(1024), rows_per_image: Some(1) },
                extent(256, 1),
            );
        }
    }

    pub fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// Shows `preview`'s colour filling what is selected on its layer, in that layer's place
    /// among the others, from the next render on (none: the layers as they are). The layer's
    /// pixels don't change. Shown only while something is selected; follows the selection as it
    /// changes.
    pub fn set_fill_preview(&mut self, preview: Option<FillPreview>) {
        if self.fill_preview == preview {
            return;
        }
        // composited again where it showed and will show
        if let Some(selection) = self.selection.as_ref() {
            self.dirty = self.dirty.union(selection.bounds);
        }
        self.fill_preview = preview;
    }

    /// The fill shown while something is selected (see [`Canvas::set_fill_preview`]).
    pub fn fill_preview(&self) -> Option<FillPreview> {
        self.fill_preview
    }

    /// While something is selected, a dark line shows where it fades out to a tenth selected
    /// (`shown`): the outer reach of its feathering, as that is dragged. Drawn with the selection's
    /// look, or alone where it has none (Color Fill's fill showing it).
    pub fn set_selection_edge(&mut self, shown: bool) {
        self.selection_edge = shown;
    }

    /// Copies `layer` aside to transform it (ending a transform still open, kept).
    pub fn begin_transform(&mut self, layer: LayerId) {
        self.end_stroke();
        if self.is_transforming() {
            self.end_transform(true);
        }
        self.ops.push(Op::TransformBegin(layer));
    }

    /// Starts transforming `layers` together (the first as [`Self::begin_transform`] does).
    pub fn begin_transform_layers(&mut self, layers: &[LayerId]) {
        let Some((first, rest)) = layers.split_first() else { return };
        self.begin_transform(*first);
        self.ops.extend(rest.iter().map(|id| Op::TransformAlso(*id)));
    }

    /// Redraws the layer being transformed from its copy: `to_source` maps layer pixel
    /// coordinates to copy pixel coordinates (3 × 3, row-major).
    pub fn set_transform(&mut self, to_source: [f32; 9], resample: Resample) {
        if to_source.iter().all(|v| v.is_finite()) {
            self.replace_placement(Op::TransformSet { to_source, resample });
        }
    }

    /// Redraws the layer being transformed from its copy as a warp: `vertices` are triangles, three
    /// corners each of (layer x, y, copy x, y) in pixels.
    pub fn set_transform_mesh(&mut self, vertices: &[[f32; 4]], resample: Resample) {
        if vertices.iter().flatten().all(|v| v.is_finite()) {
            self.replace_placement(Op::TransformMesh { vertices: vertices.to_vec(), resample });
        }
    }

    /// Starts liquifying the layer being edited (begun with [`Self::begin_transform`]): a field of
    /// no offsets, which [`Self::liquify_stamps`] draws into and [`Filter::Liquify`] shows.
    pub fn begin_liquify(&mut self) {
        self.ops.push(Op::LiquifyBegin);
    }

    /// Layer `layer` is edited along with the one begun with [`Self::begin_transform`]: liquify
    /// pushes it the same way (a layer's mask), and the edit's end keeps or puts back both.
    pub fn transform_also(&mut self, layer: LayerId) {
        self.ops.push(Op::TransformAlso(layer));
    }

    /// The adjustment being edited shows only where it is painted on from now on: strokes begun with
    /// [`Self::begin_pencil_stroke`] paint where (within the selection).
    pub fn begin_pencil(&mut self) {
        self.ops.push(Op::PencilBegin);
    }

    /// Whether an adjustment is being painted on, counting queued work.
    pub fn is_pencil(&self) -> bool {
        let mut on = self.pencil.is_some();
        for op in &self.ops {
            match op {
                Op::PencilBegin => on = true,
                Op::TransformEnd { .. } => on = false,
                _ => {}
            }
        }
        on
    }

    /// A stroke that paints the adjustment on (see [`Self::begin_pencil`]); stamps are added as for
    /// any stroke and [`Self::end_stroke`] ends it.
    pub fn begin_pencil_stroke(&mut self, layer: LayerId, style: StrokeStyle) {
        self.end_stroke();
        self.prediction.clear();
        (self.laid_count, self.laid_second_count) = (0, 0);
        self.active = Some(ActiveStroke::new(layer, style, true, None));
    }

    /// A step of the liquify brush: `stamps` added up, then the field carried along by them.
    pub fn liquify_stamps(&mut self, stamps: &[LiquifyStamp]) {
        if !stamps.is_empty() {
            self.ops.push(Op::LiquifyStamps(stamps.to_vec()));
        }
    }

    /// The liquify field kept at `amount` of itself.
    pub fn liquify_scale(&mut self, amount: f32) {
        self.ops.push(Op::LiquifyScale(amount));
    }

    /// The liquify field back to no offsets.
    pub fn liquify_clear(&mut self) {
        self.ops.push(Op::LiquifyClear);
    }

    /// Closes the liquify field's open step: what changed since the last is kept to undo (a step
    /// that changed nothing too), and nothing is left to redo. The oldest steps go once they hold
    /// more than the history's share.
    pub fn liquify_mark(&mut self) {
        self.ops.push(Op::LiquifyMark);
    }

    /// Takes the liquify field's open step back: the field as its last closed step left it (see
    /// [`Self::liquify_mark`]), its steps to undo and redo as they were.
    pub fn liquify_take_back(&mut self) {
        self.ops.push(Op::LiquifyTakeBack);
    }

    /// The liquify field as it was before its last closed step (see [`Self::liquify_mark`]), or
    /// as the last one undone left it. The caller closes a step still open first.
    pub fn liquify_undo(&mut self) {
        self.ops.push(Op::LiquifyUndo);
    }

    pub fn liquify_redo(&mut self) {
        self.ops.push(Op::LiquifyRedo);
    }

    /// How many closed steps the liquify field can undo and redo, as the work run so far leaves it
    /// (the oldest go when they hold too much).
    pub fn liquify_steps(&self) -> (usize, usize) {
        self.liquify.as_ref().map_or((0, 0), |f| (f.undo.len(), f.redo.len()))
    }

    /// Sets the liquify field aside with its steps, before the edit it is in ends: the next edit
    /// begun can take it up again ([`Self::resume_liquify`]); a new field lets it go.
    pub fn keep_liquify(&mut self) {
        self.ops.push(Op::LiquifyKeep);
    }

    /// Takes up the liquify field set aside, for the edit just begun (with [`Self::begin_transform`]).
    pub fn resume_liquify(&mut self) {
        self.ops.push(Op::LiquifyResume);
    }

    /// Lets the liquify field set aside go.
    pub fn forget_liquify(&mut self) {
        self.ops.push(Op::LiquifyForget);
    }

    /// Whether a liquify field is set aside that fits this canvas, as the work run so far leaves
    /// it.
    pub fn keeps_liquify(&self) -> bool {
        let (w, h) = (self.width.div_ceil(2), self.height.div_ceil(2));
        self.kept_liquify.as_ref().is_some_and(|f| f.texture.width() == w && f.texture.height() == h)
    }

    /// Layer `id` copied aside to be transformed (or adjusted) from.
    fn copy_aside(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        id: LayerId,
    ) -> Option<Transforming> {
        let layer = self.layers.get(&id)?;
        let before = self.spare_before.take().unwrap_or_else(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("transform source"),
                size: extent(self.width, self.height),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: LAYER_FORMAT,
                usage: wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        });
        encoder.copy_texture_to_texture(
            copy_at(&layer.texture, 0, 0),
            copy_at(&before, 0, 0),
            extent(self.width, self.height),
        );
        let view = before.create_view(&wgpu::TextureViewDescriptor::default());
        let masked = self.selection.is_some();
        let chosen = self.selection.as_ref().map_or(&self.everything, |s| &s.view);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transform source"),
            layout: &self.pipelines.transform_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(chosen) },
            ],
        });
        let before_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("adjustment copy"),
            layout: &self.pipelines.before_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&self.table_view) },
            ],
        });
        Some(Transforming { layer: id, before, bind, masked, before_bind })
    }

    /// The liquify field's bind group with the edit's copy: its bits where the field is kept in
    /// integers, else as the copy's second texture.
    fn liquify_bind(&self, device: &wgpu::Device, field: &wgpu::TextureView) -> wgpu::BindGroup {
        match self.liquify_field_bind(device, field) {
            Some(bind) if self.liquifies_in_integers() => bind,
            _ => self.copy_bind_with(device, field),
        }
    }

    /// The edit's copy and `second` bound as an adjustment's last-pass group.
    fn copy_bind_with(&self, device: &wgpu::Device, second: &wgpu::TextureView) -> wgpu::BindGroup {
        let fallback;
        let copy = match &self.transforming {
            Some(t) => {
                fallback = t.before.create_view(&wgpu::TextureViewDescriptor::default());
                &fallback
            }
            None => &self.everything,
        };
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("adjustment copy"),
            layout: &self.pipelines.before_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(copy) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(second) },
            ],
        })
    }

    /// Redraws the layer being edited (begun with [`Self::begin_transform`]) from its copy through
    /// `filter`; [`Self::end_transform`] keeps it or puts the layer back.
    pub fn set_filter(&mut self, filter: Filter) {
        self.replace_placement(Op::FilterSet(filter));
    }

    /// Whether adjustments leave the layer's alpha as it is, as its Alpha Lock asks.
    pub fn set_filter_keeps_alpha(&mut self, on: bool) {
        self.filter_keeps_alpha = on;
    }

    /// Queues a redraw of the layer being transformed; only the latest needs drawing.
    fn replace_placement(&mut self, op: Op) {
        if let Some(Op::TransformSet { .. } | Op::TransformMesh { .. } | Op::FilterSet(_) | Op::PluginFilter(_)) =
            self.ops.last()
        {
            self.ops.pop();
        }
        self.ops.push(op);
    }

    /// Ends the transform: `commit` keeps it as one undo step, otherwise the layer is put back.
    pub fn end_transform(&mut self, commit: bool) {
        self.ops.push(Op::TransformEnd { commit, within: None });
    }

    /// Ends the transform as [`Canvas::end_transform`] does, the layers changed only inside
    /// `within`: an undo step keeps only that part of them.
    pub fn end_transform_within(&mut self, commit: bool, within: IRect) {
        self.ops.push(Op::TransformEnd { commit, within: Some(within) });
    }

    /// Whether a transform is open, counting queued work.
    pub fn is_transforming(&self) -> bool {
        let mut open = self.transforming.is_some();
        for op in &self.ops {
            match op {
                Op::TransformBegin(_) => open = true,
                Op::TransformEnd { .. } => open = false,
                _ => {}
            }
        }
        open
    }

    /// Creates textures for layers that have none yet: the document's and those queued work
    /// refers to (a layer can be added, painted and merged away before a frame is drawn).
    fn sync_layers(&mut self, gpu: &Gpu, doc: &Document) {
        let mut ids: Vec<LayerId> = doc.pixel_layer_ids().collect();
        for op in &self.ops {
            match op {
                Op::Record(d)
                | Op::Duplicate { before: d, .. }
                | Op::MergeDown { before: d, .. }
                | Op::MergeMany { before: d, .. }
                | Op::ApplyMask { before: d, .. }
                | Op::Flatten { before: d, .. } => ids.extend(d.pixel_layer_ids()),
                Op::Commit(s) => ids.push(s.layer),
                Op::Clear(id, _)
                | Op::Invert(id, _)
                | Op::Fill(id, _)
                | Op::Wipe(id)
                | Op::TransformBegin(id)
                | Op::TransformAlso(id) => {
                    ids.push(*id);
                }
                Op::Write { layers, .. } => ids.extend(layers.iter().map(|(id, ..)| *id)),
                Op::Flip { layers, .. } => ids.extend(layers.iter().copied()),
                Op::Put(id, _)
                | Op::PutRegion { layer: id, .. }
                | Op::Hold(id)
                | Op::RedrawFrom { layer: id, .. }
                | Op::Over { layer: id, .. } => {
                    ids.push(*id);
                }
                Op::Release { before: Some(d), .. } => ids.extend(d.pixel_layer_ids()),
                _ => {}
            }
            if let Op::Duplicate { pairs, .. } = op {
                ids.extend(pairs.iter().flat_map(|(from, to)| [*from, *to]));
            }
            if let Op::MergeDown { upper, lower, .. } = op {
                ids.extend([*upper, *lower]);
            }
            if let Op::MergeMany { uppers, lower, .. } = op {
                ids.extend(uppers.iter().copied().chain([*lower]));
            }
            if let Op::Flatten { into, .. } = op {
                ids.push(*into);
            }
        }
        if let Some(s) = self.active {
            ids.push(s.layer);
        }
        let (read, written) = self.ops_layers();
        self.restore_all(gpu, read, false);
        self.restore_all(gpu, written, true);
        let mut added = false;
        // spares cleared before this render's work
        let mut clears: Option<wgpu::CommandEncoder> = None;
        for id in ids {
            if self.layers.contains_key(&id) || self.parked.contains_key(&id) {
                continue;
            }
            // a kept texture, cleared, else a new one (new textures are zeroed: transparent)
            let spare = self.take_spare();
            let reused = spare.is_some();
            let texture = spare.unwrap_or_else(|| texture(&gpu.device, "layer", self.width, self.height, LAYER_FORMAT));
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            if reused {
                let encoder = clears.get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
                drop(render_pass(encoder, "spare cleared", &view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)));
            }
            self.layers.insert(id, LayerGpu { texture, view });
            added = true;
        }
        if let Some(encoder) = clears {
            gpu.queue.submit([encoder.finish()]);
        }
        if added {
            self.invalidate();
        }
    }

    /// Drops the textures of layers that neither the document nor the history refers to.
    fn collect_layers(&mut self, doc: &Document) {
        let mut keep: HashSet<LayerId> = doc.layer_ids().collect();
        for step in self.undo.iter().chain(self.redo.iter()) {
            if let Some(d) = &step.doc {
                keep.extend(d.layer_ids());
            }
            keep.extend(step.pixels.iter().map(|s| s.layer));
        }
        for op in &self.ops {
            if let Op::Record(d)
            | Op::Duplicate { before: d, .. }
            | Op::MergeDown { before: d, .. }
            | Op::MergeMany { before: d, .. }
            | Op::ApplyMask { before: d, .. }
            | Op::Flatten { before: d, .. }
            | Op::Release { before: Some(d), .. }
            | Op::Write { before: Some(d), .. } = op
            {
                keep.extend(d.layer_ids());
            }
        }
        // and the planes of the stores they keep, and of those the history keeps
        let planes = self.planes_kept(&keep);
        keep.extend(planes);
        if let Some(store) = self.smudge.as_ref().and_then(|s| s.store.as_ref()) {
            keep.extend(store.planes);
        }
        self.stores.retain(|layer, _| keep.contains(layer));
        let gone: Vec<LayerId> = self.layers.keys().filter(|id| !keep.contains(id)).copied().collect();
        for id in gone {
            if let Some(layer) = self.layers.remove(&id) {
                self.keep_spare(layer.texture);
            }
        }
        self.parked.retain(|id, _| keep.contains(id));
        self.pictures.retain(|id, _| keep.contains(id));
        self.needed_at.retain(|id, _| keep.contains(id));
    }

    /// Records and submits everything queued, recomposites what changed and draws to `target`.
    /// Undoing a structural step puts the earlier document into `doc`.
    pub fn render(&mut self, gpu: &Gpu, doc: &mut Document, target: Option<Target<'_>>) {
        let started = std::time::Instant::now();
        self.sync_layers(gpu, doc);
        // the stroke's bind goes with the open stroke's grain
        let full_grain = self.active.as_ref().and_then(|a| a.style.full_grain);
        if full_grain != self.bound_full_grain {
            self.bound_full_grain = full_grain;
            self.bind_brush_images(&gpu.device);
        }
        if !self.brush_images && self.wants_brush_images() {
            self.prepare_brush_images(gpu);
        }
        let device = &gpu.device;
        // groups flattened or merged are composited on their own, whatever they are
        let flattening = self.ops.iter().filter_map(|op| match op {
            Op::Flatten { before, .. } | Op::MergeMany { before, .. } => Some(before.max_depth()),
            _ => None,
        });
        let depth = flattening.max().unwrap_or(0);
        self.make_groups(device, depth);
        // the rule's lists free for this render's work (what read them before has been sent)
        self.rule_lists.begin();
        self.fragments.rule_lists_begin();
        // no more stamps than one upload takes (room left for the predicted tail): the rest wait for
        // a render after this one's
        let most_stamps = self.stamps_at_once.min(Self::stamps_in_a_buffer(device) / 2).max(1);
        // (a stroke painting in place laid again from scratch goes back to a mark instead, where it can)
        let ops = without_passing_tips(std::mem::take(&mut self.ops));
        let ops = self.rewound(ops);
        // a stroke laid again whole as it ends (or from a mark it went back to), in a render that
        // shows the canvas: laid for so long (see `RELAY_AT_ONCE`) and as much as the GPU gets
        // through soon after (see `RELAY_GPU_MS`), in pieces no bigger, the rest left to the
        // renders after, until its end is reached
        let rewinds = ops.iter().any(|op| matches!(op, Op::RewindInPlace(_)));
        let relays = target.is_some() && (self.relaying || rewinds || lays_ended_stroke_again(&ops));
        let relay_most = if relays { self.relay_most(gpu) } else { u64::MAX };
        let ops = in_pieces(ops, self.full(), (self.work_at_once, self.work_at_once.min(relay_most)), most_stamps);
        let (ops, held_back) = {
            let (mut taken, mut count) = (Vec::with_capacity(ops.len()), 0u64);
            let mut ops = ops.into_iter();
            let mut held_back = false;
            while let Some(op) = ops.next() {
                let n = if let Op::Stamps { instances, .. } = &op { instances.len() as u64 } else { 0 };
                if count > 0 && count.saturating_add(n) > most_stamps {
                    let rest: Vec<Op> = std::iter::once(op).chain(ops.by_ref()).collect();
                    self.ops.splice(0..0, rest);
                    held_back = true;
                    break;
                }
                count = count.saturating_add(n);
                taken.push(op);
            }
            (taken, held_back)
        };

        // this frame's stamps in one upload
        let mut instances: Vec<StampInstance> = Vec::new();
        for op in &ops {
            if let Op::Stamps { instances: i, .. } = op {
                instances.extend_from_slice(i);
            }
        }
        // the predicted tail goes last, drawn with the canvas
        let predicted_first = u32::try_from(instances.len()).unwrap_or(u32::MAX);
        if target.is_some() {
            instances.extend_from_slice(&self.prediction);
        }
        let predicted = predicted_first..u32::try_from(instances.len()).unwrap_or(u32::MAX);
        let needed = instances.len() as u64;
        if needed > self.stamp_capacity {
            // doubled for the strokes to come, as far as a buffer goes
            self.stamp_capacity = needed.next_power_of_two().min(Self::stamps_in_a_buffer(device)).max(needed);
            self.stamp_buffer = stamp_buffer(device, self.stamp_capacity);
        }
        if !instances.is_empty() {
            gpu.queue.write_buffer(&self.stamp_buffer, 0, bytemuck::cast_slice(&instances));
        }

        // the display takes four slots, and frosted panels three and one for each
        let frosted = target.as_ref().and_then(|t| t.backdrop).map_or(0, |b| b.regions.len() + b.windows.len() + 3);
        // remaking the caches composites the layers once more
        let cached = if self.cache_composites { doc.layers().len() + 2 } else { 0 };
        let worked: usize = ops.iter().map(|op| self.slots_for(op, &ops)).sum();
        let veiled = usize::from(self.veil.is_some());
        let slots = (worked + doc.layers().len() + 4 + veiled + frosted + cached) as u64;
        if slots > self.uniform_slots {
            self.uniform_slots = slots.next_power_of_two();
            let (buffer, bind) = uniforms(device, &self.pipelines.uniform_layout, self.uniform_slots);
            self.uniform_buffer = buffer;
            self.uniform_bind = bind;
        }
        // the uniforms stamps painted in place take: a stamp's own and, for wet paint, its pass's
        // (at most one a stamp, the stamps held back from before among them). Paint laid apart is
        // put together after each lot of stamps, each lot of its second's, and twice as a stroke
        // ends. Too few passes and none of it is written: the stroke, started again, comes out
        // with nothing (a stamp cut into windows takes more uniforms: `smudge.rs` makes room)
        let held = self.smudge.as_ref().map_or(0, |s| s.pending.len() as u64);
        let (smudge_count, wet_count) = ops.iter().fold((2 * held + 1, held + 1), |(slots, passes), op| match op {
            Op::Stamps { second: true, .. } => (slots + 1, passes),
            Op::Stamps { instances, style, .. } if style.in_place() => {
                let stamps = instances.len() as u64;
                (slots + 2 * stamps + 1, passes + stamps)
            }
            Op::Commit(stroke) if stroke.style.in_place() => (slots + 2, passes),
            _ => (slots, passes),
        });
        let smudge_count = smudge_count * SMUDGE_UNIFORM_SIZE.div_ceil(SLOT);
        if smudge_count > self.smudge_capacity {
            self.smudge_capacity = smudge_count.next_power_of_two();
            self.smudge_params = smudge_params(device, self.smudge_capacity);
        }
        if wet_count > self.wet_capacity {
            self.wet_capacity = wet_count.next_power_of_two();
            self.wet_params = wet_params(device, self.wet_capacity);
        }
        let mut uniforms = UniformData::default();
        let mut smudge_uniforms = UniformData::default();
        let mut wet_uniforms = UniformData::default();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("canvas") });

        let mut next_instance = 0u32;
        let mut history_changed = false;
        // the upload buffers this render's work copies from, given back once it is sent
        let mut uploaded: Vec<wgpu::Buffer> = Vec::new();
        // what is worked on, for the caches: other work drops them
        let live = self.caches.as_ref().or(self.remake.as_ref().map(|r| &r.caches)).map(|c| c.live_layers.clone());
        // the layers a stroke was put into in this render's work so far, and whether the rest of
        // the work waits for a render of its own
        let mut committed: Vec<LayerId> = Vec::new();
        let mut deferred = held_back;
        // stamps' work recorded and not sent yet
        let mut recorded = 0u64;
        let mut relay_until = relays.then(|| started + self.relay_at_once);
        let mut relaid = false;
        let mut relay_laid = 0u64;
        // when what was recorded was last sent, laying a stroke again (see `RELAY_SEND_EVERY`)
        let mut relay_sent_at = started;
        self.relaying = false;
        // paint laid in place, in a render that shows the canvas: as much as the GPU gets through in
        // a little while (see `IN_PLACE_FRAME_MS`), the rest left to the renders after
        let in_place_most = self.in_place_most(gpu, target.is_some());
        let mut in_place_laid = 0u64;
        self.catching_up = false;
        let full = self.full();
        let mut ops = ops.into_iter();
        while let Some(op) = ops.next() {
            // (what the paint's next stamps don't take with them is put together before other work)
            let joins = matches!(&op, Op::Stamps { second: false, pencil: false, clear: false, style, .. }
                if style.in_place());
            if !joins {
                self.synthesize_due(gpu, &mut encoder, &mut smudge_uniforms);
            }
            if let (Some(until), Op::Stamps { instances, style, second, .. }) = (relay_until, &op) {
                // (paint laid in place keeps to its own pace, see `in_place_most`)
                let dry = !style.in_place() || *second;
                let work = if dry { stamps_work(instances, full, false) } else { 0 };
                if relaid && (std::time::Instant::now() >= until || relay_laid.saturating_add(work) > relay_most) {
                    let rest: Vec<Op> = std::iter::once(op).chain(ops.by_ref()).collect();
                    self.ops.splice(0..0, rest);
                    self.relaying = true;
                    break;
                }
                relay_laid = relay_laid.saturating_add(work);
            }
            if let Op::Stamps { instances, style, second: false, pencil: false, .. } = &op
                && style.in_place()
            {
                let work = stamps_work(instances, full, true);
                if in_place_laid > 0 && in_place_laid.saturating_add(work) > in_place_most {
                    let rest: Vec<Op> = std::iter::once(op).chain(ops.by_ref()).collect();
                    self.ops.splice(0..0, rest);
                    // (a stroke being laid again holds the picture as it was meanwhile)
                    match relay_until {
                        Some(_) => self.relaying = true,
                        None => self.catching_up = true,
                    }
                    break;
                }
                in_place_laid = in_place_laid.saturating_add(work);
            }
            match &op {
                Op::Stamps { .. } => relaid = true,
                Op::Commit(_) | Op::Cancel => relay_until = None,
                _ => {}
            }
            if live.as_ref().is_some_and(|live| !self.keeps_caches(&op, live)) {
                self.let_go_caches(true);
            }
            // on OpenGL (ES) a stroke painting in place, which starts by copying its layer, waits
            // for a render of its own when a stroke went into that layer in this one: some
            // drivers' copy reads the layer as it was before (wet paint then picks up nothing)
            if gpu.is_gl()
                && let Op::Stamps { style, layer, .. } = &op
                && style.in_place()
                && self.smudge.as_ref().is_none_or(|s| s.layer != *layer)
                && committed.contains(layer)
            {
                let rest: Vec<Op> = std::iter::once(op).chain(ops.by_ref()).collect();
                self.ops.splice(0..0, rest);
                deferred = true;
                break;
            }
            // what is recorded goes first if this would make it too much for one piece, or (laying
            // a stroke again) once it has taken a while to record, so the GPU starts on it
            if let Op::Stamps { instances, style, second, .. } = &op {
                let work = stamps_work(instances, self.full(), style.in_place() && !second);
                let due = relay_until.is_some() && self.relay_paced && relay_sent_at.elapsed() >= RELAY_SEND_EVERY;
                if recorded > 0 && (recorded.saturating_add(work) > self.work_at_once || due) {
                    self.send_piece(gpu, &mut encoder, (&mut uniforms, &mut smudge_uniforms, &mut wet_uniforms));
                    recorded = 0;
                    relay_sent_at = std::time::Instant::now();
                }
                recorded = recorded.saturating_add(work);
            }
            // a paced canvas sends a stroke's end as a piece of its own: no stamps' work, and on a
            // slow GPU among its slowest
            if self.paced && recorded > 0 && matches!(op, Op::Commit(_)) {
                self.send_piece(gpu, &mut encoder, (&mut uniforms, &mut smudge_uniforms, &mut wet_uniforms));
                recorded = 0;
            }
            if let Op::Commit(stroke) = &op {
                committed.push(stroke.layer);
            }
            // the step a stroke put into its layer makes, noted for `step_of_stroke`
            let ending = match &op {
                Op::Commit(stroke) => Some((stroke.number, self.steps_made)),
                _ => None,
            };
            // a stroke ends: the next has a second only if it says so
            if matches!(op, Op::Commit(_) | Op::Cancel) {
                self.queued_second = None;
                self.smudge_refused = false;
            }
            match op {
                Op::Stamps { instances, wet, picks, times, style, layer, clear, second: false, .. }
                    if style.in_place() =>
                {
                    next_instance = next_instance.saturating_add(u32::try_from(instances.len()).unwrap_or(u32::MAX));
                    let stamps = (instances.as_slice(), wet.as_slice(), times.as_slice(), picks.as_slice());
                    let uniforms = (&mut smudge_uniforms, &mut wet_uniforms);
                    self.smudge_stamps(gpu, &mut encoder, uniforms, stamps, &style, layer, clear);
                }
                Op::RewindInPlace(at) => self.rewind_in_place(&mut encoder, at),
                Op::SecondReached(rect) => match self.smudge.as_mut().filter(|s| s.apart.is_some()) {
                    Some(smudge) => smudge.stale = smudge.stale.union(rect),
                    None => self.second_unsynthesized = self.second_unsynthesized.union(rect),
                },
                Op::DropSecond => {
                    self.queued_second = None;
                    // paint laid apart is laid alone from here (and put together so all over again)
                    if let Some(smudge) = self.smudge.as_mut()
                        && let Some(apart) = smudge.apart.as_mut()
                    {
                        apart.1 = 0;
                        smudge.stale_whole = true;
                    }
                }
                Op::ClearSecond(second) => {
                    self.queued_second = Some(second);
                    self.second_unsynthesized = IRect::EMPTY;
                    let (texture, view) = self.second_stroke.get(device);
                    drop(render_pass(
                        &mut encoder,
                        "second clear",
                        view,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    ));
                    self.clear_built_up(&mut encoder, texture);
                }
                Op::Stamps { instances, style, clear, pencil, second, .. } => {
                    let count = u32::try_from(instances.len()).unwrap_or(u32::MAX);
                    let first = next_instance;
                    next_instance = next_instance.saturating_add(count);
                    let (grain, grain_scale, grain_depth) =
                        style.moving_grain().map_or((-1, 1.0, 0.0), |(g, s, d)| (g as i32, s, d));
                    let own_grain = self.full_grain_bind(device, &style);
                    let offset = uniforms.push(&StampUniform {
                        canvas_size: [self.width as f32, self.height as f32],
                        hardness: style.hardness.clamp(0.0, 1.0),
                        shape: style.shape.map_or(-1, |s| s as i32),
                        color: [style.color[0], style.color[1], style.color[2], 1.0],
                        grain,
                        grain_scale,
                        grain_depth,
                        grain_brightness: style.grain_brightness,
                        grain_contrast: style.grain_contrast,
                        grain_rotation: style.grain_rotation,
                        grain_blend: style.grain_blend,
                        grain_sharp: u32::from(style.grain_sharp),
                        shape_sharp: u32::from(style.shape_sharp),
                        shape_lod_cap: style.shape_lod_cap,
                        grain_side: style.grain_side,
                        tip_kind: style.tip_kind as u32,
                        secondary: [style.secondary[0], style.secondary[1], style.secondary[2], 1.0],
                    });
                    let load = if clear { wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT) } else { wgpu::LoadOp::Load };
                    // a stroke building up gradually or towards its transfer takes its rule pixel
                    // by pixel, where the GPU runs it; without compute passes every stroke is laid
                    // so, in fragment passes (see `fragments`)
                    let in_fragments = self.pipelines.fragments.is_some();
                    let rule = by_rule(style.rendering).filter(|_| self.pipelines.compute.is_some());
                    if rule.is_some() && count > 0 && self.rule_out.is_none() {
                        self.rule_out = self.made_or_told(device, |device| {
                            device.create_buffer(&wgpu::BufferDescriptor {
                                label: Some("stamp rule"),
                                size: u64::from(RULE_PART * RULE_PART) * 8,
                                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                                mapped_at_creation: false,
                            })
                        });
                    }
                    let (texture, target) = match (&self.pencil, pencil) {
                        _ if second => self.second_stroke.get(device),
                        (Some(mask), true) => (&mask.texture, &mask.view),
                        _ => (&self.stroke, &self.stroke_view),
                    };
                    let (texture, target) = (texture.clone(), target.clone());
                    if in_fragments {
                        if clear {
                            drop(render_pass(&mut encoder, "stamps clear", &target, load));
                            self.clear_built_up(&mut encoder, &texture);
                        }
                        if count > 0 {
                            let brush = own_grain.clone().unwrap_or_else(|| self.brush_bind.clone());
                            let rule = Canvas::fragment_rule(style.rendering);
                            self.lay_by_rule_in_fragments(
                                gpu,
                                &mut encoder,
                                (offset, &brush),
                                &instances,
                                (&texture, &target),
                                rule,
                            );
                        }
                    } else if let (Some(rule), true) = (rule, count > 0) {
                        if clear {
                            drop(render_pass(&mut encoder, "stamps clear", &target, load));
                        }
                        let brush = own_grain.clone().unwrap_or_else(|| self.brush_bind.clone());
                        self.lay_by_rule(
                            gpu,
                            &mut encoder,
                            (offset, &brush),
                            &instances,
                            first,
                            (&texture, &target),
                            rule,
                        );
                    } else {
                        let mut pass = render_pass(&mut encoder, "stamps", &target, load);
                        if count > 0 {
                            pass.set_pipeline(match style.rendering {
                                Rendering::Strongest => &self.pipelines.stamp_max,
                                _ => &self.pipelines.stamp,
                            });
                            pass.set_bind_group(0, &self.uniform_bind, &[offset]);
                            pass.set_bind_group(1, own_grain.as_ref().unwrap_or(&self.brush_bind), &[]);
                            let start = u64::from(first) * size_of::<StampInstance>() as u64;
                            let end = u64::from(next_instance) * size_of::<StampInstance>() as u64;
                            pass.set_vertex_buffer(0, self.stamp_buffer.slice(start..end));
                            pass.draw(0..6, 0..count);
                        }
                        drop(pass);
                    }
                    // a dual brush's paint laid in place: put together again where the second went
                    // (with the paint's next stamps, or before other work: put together again over
                    // both, it comes out the same, nothing reading what it puts together), or where
                    // it went before the paint began as the stroke ends
                    if second {
                        let rect = instances.iter().fold(IRect::EMPTY, |r, s| {
                            let at = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
                            r.union(IRect::around(at, s.radius * s.roundness.max(1.0) * std::f32::consts::SQRT_2))
                        });
                        match self.smudge.as_ref().filter(|s| s.apart.is_some()) {
                            Some(_) if self.joins_synthesis => self.synthesis_due = self.synthesis_due.union(rect),
                            Some(_) => self.synthesize(gpu, &mut encoder, &mut smudge_uniforms, rect),
                            None => self.second_unsynthesized = self.second_unsynthesized.union(rect),
                        }
                    }
                }
                Op::Region { rect, coverage, colour } => {
                    drop(render_pass(
                        &mut encoder,
                        "region clear",
                        &self.stroke_view,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    ));
                    self.clear_built_up(&mut encoder, &self.stroke);
                    if !rect.is_empty() {
                        let format = self.pipelines.stroke_format;
                        let texels = region_texels(format, colour, &coverage);
                        let wide = texels.len() / coverage.len().max(1);
                        let row = rect.width() as usize * wide;
                        uploaded.extend(self.upload_texels(
                            device,
                            &mut encoder,
                            &self.stroke,
                            rect,
                            &texels,
                            row,
                            wide,
                        ));
                    }
                }
                Op::Commit(stroke) if stroke.style.in_place() => {
                    self.within = None;
                    // one that couldn't be begun made no step, nor takes the name of one
                    if self.smudge.is_none() {
                        self.next_name = None;
                    }
                    // wet paint's last frame, held back for the rest of it
                    let held = self.smudge.as_mut().map(|s| std::mem::take(&mut s.pending)).unwrap_or_default();
                    let uniforms = (&mut smudge_uniforms, &mut wet_uniforms);
                    self.lay_wet(gpu, &mut encoder, uniforms, &held, &stroke.style);
                    // a dual brush's paint laid apart, put together once more where it may not be as
                    // its paint and second now have it: where its second's first stamps came before
                    // the paint laid apart began, and what the stroke went back over (or over the
                    // whole stroke, wherever it was put together before, past its stamps where its
                    // second's reached, if its second went or was laid from scratch); each lot of
                    // either was put together where it went as it was laid
                    let rect = stroke.bounds.union(self.smudge.as_ref().map_or(IRect::EMPTY, |s| s.synthesized));
                    let stale = match self.smudge.as_ref() {
                        Some(s) if !s.stale_whole => s.stale.union(self.second_unsynthesized),
                        _ => rect,
                    };
                    self.second_unsynthesized = IRect::EMPTY;
                    self.synthesize(gpu, &mut encoder, &mut smudge_uniforms, stale);
                    self.finish_smudge(device, &mut encoder, rect, false);
                    history_changed = true;
                }
                // painting an adjustment on leaves the layer to the adjustment
                Op::Commit(stroke) if stroke.pencil => {
                    self.within = None;
                    if let Some(mask) = self.pencil.as_mut() {
                        mask.bounds = mask.bounds.union(stroke.bounds);
                    }
                }
                Op::Commit(stroke) => {
                    self.commit(device, &mut encoder, &mut uniforms, *stroke);
                    history_changed = true;
                }
                Op::Cancel if self.smudge.is_some() => {
                    self.finish_smudge(device, &mut encoder, IRect::EMPTY, true);
                }
                Op::Cancel => {
                    drop(render_pass(
                        &mut encoder,
                        "cancel",
                        &self.stroke_view,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    ));
                    self.clear_built_up(&mut encoder, &self.stroke);
                }
                Op::SaveTip(rect) => {
                    let (width, height) = (rect.width(), rect.height());
                    let roomy = self.tip_backup.as_ref().is_some_and(|b| b.width() >= width && b.height() >= height);
                    if !roomy {
                        // grown in steps, so a tip that grows doesn't make one every frame
                        let room = |n: u32, most: u32| n.max(1).next_multiple_of(256).min(most);
                        let (w, h) = self.tip_backup.as_ref().map_or((0, 0), |b| (b.width(), b.height()));
                        let size = (room(width.max(w), self.width), room(height.max(h), self.height));
                        let format = self.pipelines.stroke_format;
                        self.tip_backup = Some(texture(device, "tip backup", size.0, size.1, format));
                    }
                    if let Some(backup) = &self.tip_backup {
                        encoder.copy_texture_to_texture(
                            copy_at(&self.stroke, rect.x0, rect.y0),
                            copy_at(backup, 0, 0),
                            extent(width, height),
                        );
                    }
                    self.save_tip_built_up(device, &mut encoder, rect);
                }
                Op::Untip(rect) => {
                    if let Some(backup) = &self.tip_backup {
                        encoder.copy_texture_to_texture(
                            copy_at(backup, 0, 0),
                            copy_at(&self.stroke, rect.x0, rect.y0),
                            extent(rect.width(), rect.height()),
                        );
                    }
                    self.untip_built_up(&mut encoder, rect);
                }
                Op::Undo => {
                    if let Some(step) = self.undo.pop() {
                        let step = self.unpacked(device, &mut encoder, step, &mut uploaded);
                        let inverse = self.apply_step(gpu, &mut encoder, doc, step);
                        self.redo.push(inverse);
                        history_changed = true;
                    }
                }
                Op::Redo => {
                    if let Some(step) = self.redo.pop() {
                        let step = self.unpacked(device, &mut encoder, step, &mut uploaded);
                        let inverse = self.apply_step(gpu, &mut encoder, doc, step);
                        self.undo.push(inverse);
                        history_changed = true;
                    }
                }
                Op::Within(rects) => self.within = Some(rects),
                Op::Mark => self.mark = Some(self.steps_made),
                Op::Name(name) => self.next_name = Some(name),
                Op::Collapse => {
                    let since = self.mark.take().unwrap_or(u64::MAX);
                    let first = self.undo.iter().position(|s| s.made > since).unwrap_or(self.undo.len());
                    let flips = self.undo.get(first..).is_some_and(|steps| steps.iter().any(|s| s.flip.is_some()));
                    if self.undo.len() - first >= 2 && !flips {
                        let steps = self.undo.split_off(first);
                        self.undo.push(collapsed(steps));
                        history_changed = true;
                    }
                }
                Op::Invert(id, rect) => {
                    let rect = rect.intersect(self.full());
                    if !rect.is_empty()
                        && let Some(snapshot) = self.snapshot(device, &mut encoder, id, rect)
                    {
                        self.push_step(Step {
                            made: 0,
                            name: None,
                            doc: None,
                            pixels: vec![snapshot],
                            selection: None,
                            flip: None,
                            stores: Vec::new(),
                        });
                        self.encode_invert(device, &mut encoder, id, rect);
                        self.dirty = self.dirty.union(rect);
                        history_changed = true;
                    }
                }
                Op::Fill(id, rgb) => {
                    let full = self.full();
                    if let Some(snapshot) = self.snapshot(device, &mut encoder, id, full) {
                        if let Some(layer) = self.layers.get(&id) {
                            let [r, g, b] = rgb.map(|c| f64::from(c) / 255.0);
                            let colour = wgpu::Color { r, g, b, a: 1.0 };
                            drop(render_pass(&mut encoder, "fill", &layer.view, wgpu::LoadOp::Clear(colour)));
                        }
                        self.push_step(Step {
                            made: 0,
                            name: None,
                            doc: None,
                            pixels: vec![snapshot],
                            selection: None,
                            flip: None,
                            stores: Vec::new(),
                        });
                        self.dirty = full;
                        history_changed = true;
                    }
                }
                Op::Clear(id, painted) => {
                    let full = self.full();
                    let kept = painted.map_or(full, |r| r.intersect(full));
                    if let Some(snapshot) = self.snapshot(device, &mut encoder, id, kept) {
                        self.push_step(Step {
                            made: 0,
                            name: None,
                            doc: None,
                            pixels: vec![snapshot],
                            selection: None,
                            flip: None,
                            stores: Vec::new(),
                        });
                    }
                    if let Some(layer) = self.layers.get(&id) {
                        drop(render_pass(
                            &mut encoder,
                            "clear",
                            &layer.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        ));
                    }
                    self.dirty = full;
                    history_changed = true;
                }
                Op::Over { layer: id, rect, within, pixels } => {
                    let full = self.full();
                    let kept = within.intersect(rect).intersect(full);
                    if !kept.is_empty()
                        && self.layers.contains_key(&id)
                        && let Some(snapshot) = self.snapshot(device, &mut encoder, id, kept)
                    {
                        self.push_step(Step {
                            made: 0,
                            name: None,
                            doc: None,
                            pixels: vec![snapshot],
                            selection: None,
                            flip: None,
                            stores: Vec::new(),
                        });
                        let (w, h) = (rect.width(), rect.height());
                        let source = device.create_texture(&wgpu::TextureDescriptor {
                            label: Some("laid over"),
                            size: extent(w, h),
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: LAYER_FORMAT,
                            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                            view_formats: &[],
                        });
                        gpu.queue.write_texture(
                            source.as_image_copy(),
                            &pixels,
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(w * 4),
                                rows_per_image: Some(h),
                            },
                            extent(w, h),
                        );
                        let view = source.create_view(&wgpu::TextureViewDescriptor::default());
                        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("laid over"),
                            layout: &self.pipelines.transform_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: wgpu::BindingResource::TextureView(&view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu::BindingResource::TextureView(&self.everything),
                                },
                            ],
                        });
                        // each pixel from the same one of the picture, nearest
                        let (x, y) = (rect.x0 as f32, rect.y0 as f32);
                        let offset = uniforms.push(&TransformUniform {
                            r0: [1.0, 0.0, -x, 0.0],
                            r1: [0.0, 1.0, -y, 0.0],
                            r2: [0.0, 0.0, 1.0, 0.0],
                            p: [0.0, w as f32, h as f32, 0.0],
                        });
                        if let Some(layer) = self.layers.get(&id) {
                            let mut pass = render_pass(&mut encoder, "laid over", &layer.view, wgpu::LoadOp::Load);
                            pass.set_pipeline(&self.pipelines.transform);
                            scissor(&mut pass, kept);
                            pass.set_bind_group(0, &bind, &[]);
                            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                            pass.draw(0..3, 0..1);
                        }
                        self.dirty = self.dirty.union(kept);
                    }
                }
                Op::RedrawFrom { layer: id, source, size, to_source: m, resample } => {
                    self.dry(id);
                    if let Some(layer) = self.layers.get(&id) {
                        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("redrawn from"),
                            layout: &self.pipelines.transform_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: wgpu::BindingResource::TextureView(&source),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu::BindingResource::TextureView(&self.everything),
                                },
                            ],
                        });
                        let filter = match resample {
                            Resample::Nearest => 0.0,
                            Resample::Bilinear => 1.0,
                            Resample::Bicubic => 2.0,
                        };
                        let [a, b, c, d, e, f, g, h, i] = m;
                        let offset = uniforms.push(&TransformUniform {
                            r0: [a, b, c, 0.0],
                            r1: [d, e, f, 0.0],
                            r2: [g, h, i, 0.0],
                            p: [filter, size.0 as f32, size.1 as f32, 0.0],
                        });
                        let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                        let mut pass = render_pass(&mut encoder, "redrawn from", &layer.view, clear);
                        pass.set_pipeline(&self.pipelines.transform);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                        pass.draw(0..3, 0..1);
                    }
                    self.dirty = self.full();
                }
                Op::Put(id, pixels) => {
                    if let Some(layer) = self.layers.get(&id) {
                        let (full, row) = (self.full(), self.width as usize * 4);
                        uploaded.extend(self.upload(device, &mut encoder, &layer.texture, full, &pixels, 0, row));
                    }
                    self.dirty = self.full();
                }
                Op::PutRegion { layer: id, x, y, width, height, pixels } => {
                    self.dry(id);
                    let at = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
                    let rect = IRect::new(at(x), at(y), at(x.saturating_add(width)), at(y.saturating_add(height)));
                    if let Some(layer) = self.layers.get(&id) {
                        let row = width as usize * 4;
                        uploaded.extend(self.upload(device, &mut encoder, &layer.texture, rect, &pixels, 0, row));
                    }
                    self.dirty = self.dirty.union(rect.intersect(self.full()));
                }
                Op::Hold(id) => {
                    let full = self.full();
                    self.held = self.snapshot(device, &mut encoder, id, full);
                    self.held_quietly = false;
                }
                Op::HoldQuietly => self.held_quietly = self.held.is_some(),
                Op::Release { keep, before } => {
                    let held = self.held.take();
                    self.held_quietly = false;
                    if keep {
                        if held.is_some() || before.is_some() {
                            self.push_step(Step {
                                made: 0,
                                name: None,
                                doc: before,
                                pixels: held.into_iter().collect(),
                                selection: None,
                                flip: None,
                                stores: Vec::new(),
                            });
                            history_changed = true;
                        }
                    } else if let Some(s) = held
                        && let Some(layer) = self.layers.get(&s.layer)
                        && let Some(texture) = s.texture()
                    {
                        encoder.copy_texture_to_texture(
                            copy_at(texture, 0, 0),
                            copy_at(&layer.texture, s.rect.x0, s.rect.y0),
                            extent(s.rect.width(), s.rect.height()),
                        );
                    }
                    self.dirty = self.full();
                }
                Op::Flip { layers, horizontal, before } => {
                    // undone by flipping again: nothing kept (but the document as it was, if it
                    // changed too); the planes of their stores flipped with them
                    let layers = self.with_planes(&layers);
                    let step = Step {
                        made: 0,
                        name: None,
                        doc: before,
                        pixels: Vec::new(),
                        selection: None,
                        flip: Some((layers.clone(), horizontal)),
                        stores: Vec::new(),
                    };
                    self.push_step(step);
                    self.encode_flip(device, &mut encoder, &layers, horizontal);
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::Write { layers, before } => {
                    let snapshots: Vec<Snapshot> = layers
                        .iter()
                        .filter_map(|(id, rect, _)| self.snapshot(device, &mut encoder, *id, *rect))
                        .collect();
                    let document_changed = before.is_some();
                    if !snapshots.is_empty() || document_changed {
                        self.push_step(Step {
                            made: 0,
                            name: None,
                            doc: before,
                            pixels: snapshots,
                            selection: None,
                            flip: None,
                            stores: Vec::new(),
                        });
                    }
                    for (id, rect, pixels) in layers {
                        let Some(layer) = self.layers.get(&id) else { continue };
                        // copied in the encoder's order, so the snapshot above is taken first
                        let row = rect.width() as usize * 4;
                        uploaded.extend(self.upload(device, &mut encoder, &layer.texture, rect, &pixels, 0, row));
                        self.dirty = self.dirty.union(rect);
                    }
                    if document_changed {
                        self.dirty = self.full();
                    }
                    history_changed = true;
                }
                Op::TransformBegin(id) => {
                    self.transform_more.clear();
                    if let Some(t) = self.copy_aside(device, &mut encoder, id) {
                        self.transforming = Some(t);
                    }
                }
                Op::TransformAlso(id) => {
                    if let Some(t) = self.copy_aside(device, &mut encoder, id) {
                        self.transform_more.push(t);
                    }
                }
                Op::TransformSet { to_source: m, resample } => {
                    let lit = self.transform_stores_too(device, &mut encoder);
                    let mut drew = false;
                    for t in self.transforming.iter().chain(&self.transform_more) {
                        let Some(layer) = self.layers.get(&t.layer) else { continue };
                        let filter = match resample {
                            Resample::Nearest => 0.0,
                            Resample::Bilinear => 1.0,
                            Resample::Bicubic => 2.0,
                        };
                        let [a, b, c, d, e, f, g, h, i] = m;
                        let offset = uniforms.push(&TransformUniform {
                            r0: [a, b, c, 0.0],
                            r1: [d, e, f, 0.0],
                            r2: [g, h, i, 0.0],
                            p: [filter, self.width as f32, self.height as f32, if t.masked { 1.0 } else { 0.0 }],
                        });
                        let mut pass = render_pass(
                            &mut encoder,
                            "transform",
                            &layer.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        if t.masked {
                            pass.set_pipeline(&self.pipelines.transform_static);
                            pass.set_bind_group(0, &t.bind, &[]);
                            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                            pass.draw(0..3, 0..1);
                        }
                        pass.set_pipeline(&self.pipelines.transform);
                        pass.set_bind_group(0, &t.bind, &[]);
                        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                        pass.draw(0..3, 0..1);
                        drop(pass);
                        drew = true;
                    }
                    for (layer, planes) in lit {
                        self.draw_lit(device, &mut encoder, layer, planes, &[self.full()]);
                    }
                    if drew {
                        self.dirty = self.full();
                    }
                }
                Op::TransformMesh { vertices, resample } => {
                    let filter = match resample {
                        Resample::Nearest => 0.0,
                        Resample::Bilinear => 1.0,
                        Resample::Bicubic => 2.0,
                    };
                    let bytes: &[u8] = bytemuck::cast_slice(&vertices);
                    let count = u32::try_from(vertices.len()).unwrap_or(0);
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("warp mesh"),
                        size: (bytes.len() as u64).max(16),
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    // written before this frame's commands run
                    gpu.queue.write_buffer(&buffer, 0, bytes);
                    let lit = self.transform_stores_too(device, &mut encoder);
                    let mut drew = false;
                    for t in self.transforming.iter().chain(&self.transform_more) {
                        let Some(layer) = self.layers.get(&t.layer) else { continue };
                        let offset = uniforms.push(&TransformUniform {
                            r0: [0.0; 4],
                            r1: [0.0; 4],
                            r2: [0.0; 4],
                            p: [filter, self.width as f32, self.height as f32, if t.masked { 1.0 } else { 0.0 }],
                        });
                        let mut pass = render_pass(
                            &mut encoder,
                            "warp",
                            &layer.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        if t.masked {
                            pass.set_pipeline(&self.pipelines.transform_static);
                            pass.set_bind_group(0, &t.bind, &[]);
                            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                            pass.draw(0..3, 0..1);
                        }
                        if count > 0 {
                            pass.set_pipeline(&self.pipelines.mesh);
                            pass.set_bind_group(0, &t.bind, &[]);
                            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                            pass.set_vertex_buffer(0, buffer.slice(..));
                            pass.draw(0..count, 0..1);
                        }
                        drop(pass);
                        drew = true;
                    }
                    for (layer, planes) in lit {
                        self.draw_lit(device, &mut encoder, layer, planes, &[self.full()]);
                    }
                    if drew {
                        self.dirty = self.full();
                    }
                }
                Op::FilterSet(filter) => {
                    self.filter(gpu, &mut encoder, &mut uniforms, filter);
                }
                Op::PluginFilter(filter) => {
                    self.plugin_filter(gpu, &mut encoder, &mut uniforms, &filter);
                }
                Op::LiquifyBegin => {
                    // in floats, or in integers holding their bits where the GPU can't draw into floats
                    let format = self.pipelines.liquify.as_ref().map_or(fragments::LIQUIFY_FIELD_FORMAT, |l| l.format);
                    let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
                    let field = texture(device, "liquify field", width, height, format);
                    let view = field.create_view(&wgpu::TextureViewDescriptor::default());
                    let marked = texture(device, "liquify marked", width, height, format);
                    let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                    drop(render_pass(&mut encoder, "liquify clear", &view, clear));
                    let marked_view = marked.create_view(&wgpu::TextureViewDescriptor::default());
                    drop(render_pass(&mut encoder, "liquify clear", &marked_view, clear));
                    // a new field: the one set aside goes
                    self.kept_liquify = None;
                    let bind = self.liquify_bind(device, &view);
                    self.liquify = Some(LiquifyField {
                        bind,
                        view,
                        texture: field,
                        scale: [width as f32 / self.width as f32, height as f32 / self.height as f32],
                        scratch: None,
                        marked,
                        changed: IRect::EMPTY,
                        undo: Vec::new(),
                        redo: Vec::new(),
                        bits: None,
                    });
                }
                Op::PencilBegin => {
                    let mask = texture(device, "pencil mask", self.width, self.height, self.pipelines.stroke_format);
                    let view = mask.create_view(&wgpu::TextureViewDescriptor::default());
                    drop(render_pass(
                        &mut encoder,
                        "pencil clear",
                        &view,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    ));
                    self.pencil = Some(PencilMask { texture: mask, view, bounds: IRect::EMPTY });
                    // the edit's source now takes the mask where it took the selection
                    let source = self
                        .transforming
                        .as_ref()
                        .map(|t| t.before.create_view(&wgpu::TextureViewDescriptor::default()));
                    if let Some(view) = source {
                        let bind = self.adjustment_bind(device, &view, true);
                        if let Some(t) = self.transforming.as_mut() {
                            t.bind = bind;
                            t.masked = true;
                        }
                    }
                }
                Op::LiquifyStamps(stamps) => self.liquify_step(gpu, &mut encoder, &mut uniforms, &stamps, 1.0),
                Op::LiquifyScale(amount) => self.liquify_step(gpu, &mut encoder, &mut uniforms, &[], amount),
                Op::LiquifyClear => {
                    if let Some(field) = &mut self.liquify {
                        drop(render_pass(
                            &mut encoder,
                            "liquify clear",
                            &field.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        ));
                        field.changed = IRect::from_size(field.texture.width(), field.texture.height());
                    }
                }
                Op::LiquifyMark => self.mark_field(device, &mut encoder),
                Op::LiquifyTakeBack => self.take_back_field(&mut encoder),
                Op::LiquifyUndo => self.liquify_history(device, &mut encoder, true),
                Op::LiquifyRedo => self.liquify_history(device, &mut encoder, false),
                Op::LiquifyKeep => self.kept_liquify = self.liquify.take(),
                Op::LiquifyResume => {
                    if self.keeps_liquify()
                        && let Some(mut field) = self.kept_liquify.take()
                    {
                        // read with the copy of the edit just begun
                        field.bind = self.liquify_bind(device, &field.view);
                        self.liquify = Some(field);
                    }
                }
                Op::LiquifyForget => self.kept_liquify = None,
                Op::TransformEnd { commit, within } => {
                    self.liquify = None;
                    self.blur_textures.lock().unwrap_or_else(PoisonError::into_inner).clear();
                    let painted = self.pencil.take().map(|p| p.bounds.intersect(self.full()));
                    let more = std::mem::take(&mut self.transform_more);
                    // a save made while it was open read them as they showed then
                    let ended: Vec<LayerId> = self.transforming.iter().chain(&more).map(|t| t.layer).collect();
                    for id in ended {
                        self.touched(id);
                    }
                    if let Some(t) = self.transforming.take() {
                        if commit && let Some(rect) = painted {
                            // painted on: only where it was painted changed, and nothing if nowhere
                            if !rect.is_empty() {
                                let texture = region_copy(device, &mut encoder, &t.before, rect);
                                self.push_step(Step {
                                    made: 0,
                                    name: None,
                                    doc: None,
                                    pixels: vec![Snapshot::on_gpu(t.layer, rect, texture)],
                                    selection: None,
                                    flip: None,
                                    stores: Vec::new(),
                                });
                                history_changed = true;
                            }
                            self.spare_before = Some(t.before);
                        } else if commit {
                            let full = self.full();
                            // only the part changed, when that is known
                            let part = within.map(|r| r.intersect(full)).filter(|r| !r.is_empty() && *r != full);
                            let mut spare = None;
                            let pixels = std::iter::once(t)
                                .chain(more)
                                .map(|t| match part {
                                    Some(rect) => {
                                        let texture = region_copy(device, &mut encoder, &t.before, rect);
                                        spare = Some(t.before);
                                        Snapshot::on_gpu(t.layer, rect, texture)
                                    }
                                    None => Snapshot::on_gpu(t.layer, full, t.before),
                                })
                                .collect();
                            if spare.is_some() {
                                self.spare_before = spare;
                            }
                            self.push_step(Step {
                                made: 0,
                                name: None,
                                doc: None,
                                pixels,
                                selection: None,
                                flip: None,
                                stores: Vec::new(),
                            });
                            history_changed = true;
                        } else {
                            for t in std::iter::once(t).chain(more) {
                                if let Some(layer) = self.layers.get(&t.layer) {
                                    encoder.copy_texture_to_texture(
                                        copy_at(&t.before, 0, 0),
                                        copy_at(&layer.texture, 0, 0),
                                        extent(self.width, self.height),
                                    );
                                }
                                self.spare_before = Some(t.before);
                            }
                        }
                        self.dirty = self.full();
                    }
                }
                Op::Wipe(id) => {
                    self.dry(id);
                    if let Some(layer) = self.layers.get(&id) {
                        drop(render_pass(
                            &mut encoder,
                            "wipe",
                            &layer.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        ));
                    }
                    self.dirty = self.full();
                }
                Op::Record(before) => {
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels: Vec::new(),
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::OutsideChange(name) => {
                    self.push_step(Step {
                        made: 0,
                        name: Some(name),
                        doc: None,
                        pixels: Vec::new(),
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    history_changed = true;
                }
                Op::Duplicate { pairs, before } => {
                    for (from, to) in pairs {
                        if let (Some(src), Some(dst)) = (self.layers.get(&from), self.layers.get(&to)) {
                            encoder.copy_texture_to_texture(
                                copy_at(&src.texture, 0, 0),
                                copy_at(&dst.texture, 0, 0),
                                extent(self.width, self.height),
                            );
                        }
                    }
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels: Vec::new(),
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::MergeDown { upper, lower, before, within, masks, drop_lower } => {
                    let opacity = before.layer(lower).map_or(1.0, |l| l.opacity);
                    let pixels = self.before_merge(
                        device,
                        &mut encoder,
                        &mut uniforms,
                        (lower, opacity),
                        &masks,
                        drop_lower,
                        within,
                    );
                    self.blend_layer_into(device, &mut encoder, &mut uniforms, &before, upper, lower);
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels,
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::MergeMany { uppers, lower, before, within, masks, drop_lower } => {
                    let opacity = before.layer(lower).map_or(1.0, |l| l.opacity);
                    let pixels = self.before_merge(
                        device,
                        &mut encoder,
                        &mut uniforms,
                        (lower, opacity),
                        &masks,
                        drop_lower,
                        within,
                    );
                    let mut rest = uppers.as_slice();
                    while let Some((&upper, after)) = rest.split_first() {
                        rest = after;
                        // a layer with those clipped to it just above (and merged with it): their
                        // clipping group
                        let clipped = clipped_run(&before, rest, upper);
                        if before.layer(upper).is_some_and(|l| l.kind == LayerKind::Group) {
                            self.draw_group_onto(device, &mut encoder, &mut uniforms, &before, upper, lower);
                        } else if clipped.is_empty() {
                            self.blend_layer_into(device, &mut encoder, &mut uniforms, &before, upper, lower);
                        } else {
                            rest = rest.get(clipped.len()..).unwrap_or_default();
                            self.draw_clip_group_onto(
                                device,
                                &mut encoder,
                                &mut uniforms,
                                &before,
                                upper,
                                clipped,
                                lower,
                            );
                        }
                    }
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels,
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::ApplyMask { layer, mask, before } => {
                    let pixels =
                        self.masked_in_place(device, &mut encoder, &mut uniforms, layer, mask).into_iter().collect();
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels,
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
                Op::Flatten { group, into, before } => {
                    // a new layer: no pixels of its own to keep
                    self.flatten(device, &mut encoder, &mut uniforms, &before, group, into);
                    let pixels = Vec::new();
                    self.push_step(Step {
                        made: 0,
                        name: None,
                        doc: Some(before),
                        pixels,
                        selection: None,
                        flip: None,
                        stores: Vec::new(),
                    });
                    self.dirty = self.full();
                    history_changed = true;
                }
            }
            if let Some((number, before)) = ending
                && self.steps_made > before
            {
                self.stroke_step = Some((number, self.steps_made));
            }
        }
        // (and what the work left to put together, before its uniforms are written)
        self.synthesize_due(gpu, &mut encoder, &mut smudge_uniforms);
        if history_changed {
            self.collect_layers(doc);
        }
        // a stroke's own grain goes with it once it has ended
        if self.active.is_none() && self.stroke_grain.take().is_some() {
            self.bind_brush_images(device);
        }

        if !smudge_uniforms.data.is_empty() {
            gpu.queue.write_buffer(&self.smudge_params, 0, &smudge_uniforms.data);
        }
        if !wet_uniforms.data.is_empty() {
            gpu.queue.write_buffer(&self.wet_params, 0, &wet_uniforms.data);
        }
        self.make_groups(device, group_levels(doc));
        self.ensure_caches(gpu, doc, &mut encoder, &mut uniforms);
        // after the caches: caches just made want the whole picture composited again
        let dirty = self.dirty.intersect(self.full());
        let device = &gpu.device;
        // while caches are remade, or a stroke laid again over several renders, the composite stays
        // as it was, what changed kept for after
        if self.remake.is_none() && !self.relaying {
            if !dirty.is_empty() {
                self.composite(device, doc, &mut encoder, &mut uniforms, dirty);
                self.composites = self.composites.wrapping_add(1);
                self.frost_stale = self.frost_stale.union(dirty);
            }
            self.dirty = IRect::EMPTY;
            // and what the screen shows of it while traced
            let was = self.trace.as_ref().and_then(|t| t.shows);
            self.draw_trace(device, doc, &mut encoder, &mut uniforms, dirty);
            if self.trace.as_ref().and_then(|t| t.shows) != was {
                self.frost_stale = self.full();
            }
        }

        // the veil's rectangle, the colour round the canvas and its hole, for its shader
        if let (Some(target), Some(veil)) = (target.as_ref(), self.veil.as_ref()) {
            let srgb = target.format.is_srgb();
            let around = target.surround.map(|c| if srgb { srgb_to_linear(c) } else { c });
            let mut points = [[0.0; 4]; VEIL_POINTS / 2];
            for (entry, pair) in points.iter_mut().zip(veil.hole.chunks(2)) {
                match pair {
                    [a, b] => *entry = [a[0], a[1], b[0], b[1]],
                    [a] => *entry = [a[0], a[1], 0.0, 0.0],
                    _ => {}
                }
            }
            let r = veil.rect;
            // the hole's edge is smoothed over a target pixel: that many canvas pixels
            let margin = 1.0 / target.to_screen.scale_factor().max(1e-6);
            let uniform = VeilUniform {
                rect: [r.x0 as f32, r.y0 as f32, r.width() as f32, r.height() as f32],
                surround: [around[0], around[1], around[2], veil.hole.len() as f32],
                points,
                cells: VeilCells::of(r, &veil.hole, margin).packed(),
            };
            gpu.queue.write_buffer(&veil.uniform, 0, bytemuck::bytes_of(&uniform));
        }
        if let Some(target) = target {
            // what the glass shows is worked out first: drawn in the display's own pass, a tiled
            // GPU needn't write the whole target out and read it back for a pass of its own
            let shows = |b: &Backdrop<'_>| !(b.regions.is_empty() && b.windows.is_empty()) && b.sigma > 0.0;
            let backdrop = target.backdrop.filter(shows);
            let glass = backdrop.map(|b| (b, self.frost_ready(device, &mut encoder, &mut uniforms, &target, b, None)));
            self.display(device, &mut encoder, &mut uniforms, &target, predicted, glass);
        }
        self.write_uniforms(gpu, &uniforms);
        let at = std::time::Instant::now();
        let sent = gpu.queue.submit([encoder.finish()]);
        for buffer in uploaded {
            self.uploads.give_back(buffer);
        }
        // (how fast the GPU gets through paint laid in place is seen once this is done: from when
        // this began, as OpenGL does much of the work as it is sent)
        if in_place_laid > 0 && self.in_place_sent.is_none() {
            self.in_place_sent = Some((sent.clone(), started, in_place_laid));
        }
        if relay_laid > 0 && self.relay_sent.is_none() {
            self.relay_sent = Some((sent.clone(), std::time::Instant::now(), relay_laid));
        }
        self.wait_if_paced(gpu, sent, at, true);
        self.renders = self.renders.wrapping_add(1);
        self.park_extra(gpu, doc);
        self.pack_history(gpu);
        // the work held back, in a submission after this one's (a stroke being laid again goes on in
        // the next render that shows the canvas)
        if deferred && !self.relaying && !self.catching_up {
            self.render(gpu, doc, None);
        }
    }

    /// Smudges `instances` into the stroke's layer: per stamp, the brush picks up colour and lays
    /// down what it carries, a window at a time (see `smudge.rs`), the changed pixels going back
    /// into the layer texture. Wet paint is laid a pass at a time (a display frame's input, see
    /// [`Canvas::lay_wet`]), the newest pass's stamps held back until the rest of it comes.
    fn smudge_stamps(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        (params, passes): (&mut UniformData, &mut UniformData),
        (instances, wet, times, picks): SmudgedStamps<'_>,
        style: &StrokeStyle,
        target: LayerId,
        restart: bool,
    ) {
        let device = &gpu.device;
        // redrawn from scratch: the stroke starts again on the layer as it was before it
        if restart && self.smudge.as_ref().is_some_and(|s| s.layer == target) {
            self.smudge_put_back(encoder);
            if let Some(smudge) = self.smudge.as_mut() {
                if let Some(rewind) = smudge.rewind.as_mut() {
                    rewind.restart();
                }
                // (what was put together where its second reaches past the paint is gone too)
                smudge.stale_whole = true;
                smudge.tiles.clear();
                smudge.stalled = false;
                for carry in &mut smudge.carries {
                    *carry = Carry { aside: carry.aside.take(), unkept: carry.unkept, ..Carry::new() };
                }
                smudge.resident = None;
                smudge.pending.clear();
                smudge.pass = None;
            }
            self.dirty = self.full();
        }
        if self.smudge.as_ref().is_none_or(|s| s.layer != target) {
            if self.smudge_refused || !self.layers.contains_key(&target) {
                return;
            }
            let wet_paint = style.paints_in_place();
            // paint laid in place with a second, a texturized grain, wet or burnt edges, or a
            // glaze of its own over its wet paint is laid apart, and put together with them
            let second = self.queued_second.map(|d| (d.uniform_mode(), d.threshold));
            let alone = grain_once(style) || style.wet_edges > 0.0 || style.burnt_edges > 0.0 || wet_rule(style) != 0;
            let apart = second
                .or(alone.then_some((0, -1.0)))
                .filter(|_| wet_paint)
                .map(|(mode, threshold)| (*style, mode, threshold));
            // and keeps the colour its stamps mixed (with how much of its paint shows, the stroke as
            // laid, which wet paint goes on mixing with); wet paint in the modulated mode or a
            // glaze of its own keeps how much each pixel has taken, or how far its glaze shows
            let keeps = smudge::Keeps {
                grained: apart.is_some(),
                amount: wet_paint && (style.rendering == Rendering::Gradual || wet_rule(style) != 0),
                shown: apart.is_some(),
            };
            // what it carries made first, and the stroke not begun if it can't be (past the GPU's
            // memory): begun, each frame it is in would go undrawn (the screen flashing)
            let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let in_fragments = self.pipelines.compute.is_none();
            let carry = (!in_fragments).then(|| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("smudge carry"),
                    // the carry, and the blur's two passes over it (see the shader's cs_blur_down);
                    // or wet paint's two carried-over plots and a pass's plots (see cs_wet_plots)
                    size: if wet_paint {
                        (2 * u64::from(WET_PLOT_MOST * WET_PLOT_MOST) + WET_PLOTS_TEXELS) * 16
                    } else {
                        u64::from(SMUDGE_GRID * SMUDGE_GRID) * 16 * 3
                    },
                    // (copied aside and back where a symmetry's copies take turns in it)
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            });
            let held = in_fragments.then(|| fragments::Held::new(device, wet_paint));
            if let Some(why) = pollster::block_on(invalid.pop()).or(pollster::block_on(memory.pop())) {
                log::error!("smudging: {why}");
                self.smudge_refused = true;
                self.smudge_untold = true;
                return;
            }
            // painting into the layer's store: what it works in is the store's paint
            let store =
                (style.store != 0).then(|| self.store_for_stroke(device, encoder, target, style.store)).flatten();
            // its tiles sized to its brush
            let tile = self.smudge_tiles.unwrap_or_else(|| smudge::tile_for(self.brush_across, gpu.is_gl()));
            let rewind = (wet_paint && self.rewinds && self.may_lay_again && !in_fragments && store.is_none())
                .then(|| rewind::Rewind::new(self.low_memory(), self.rewind_most, tile));
            self.smudge = Some(Smudge {
                layer: target,
                into: store.as_ref().map_or(target, |s| s.planes[0]),
                store,
                carry,
                held,
                carries: vec![Carry::new()],
                resident: None,
                wet: wet_paint,
                keeps,
                apart,
                pending: Vec::new(),
                pass: None,
                passed: None,
                tiles: smudge::Tiles::new(),
                tile,
                window: None,
                frag_window: None,
                laid: false,
                stalled: false,
                synthesized: IRect::EMPTY,
                rewind,
                stale: IRect::EMPTY,
                stale_whole: false,
            });
        }
        if style.paints_in_place() {
            let Some(smudge) = self.smudge.as_mut() else { return };
            let given = instances.iter().zip(wet).zip(times).map(|((s, w), t)| (*s, *w, *t));
            if let Some(rewind) = smudge.rewind.as_mut() {
                rewind.give(given.clone());
            }
            smudge.pending.extend(given);
            let key = |s: &(StampInstance, [f32; 8], Paced)| wet_pass(s.2.time_ms, style.preview);
            let newest = smudge.pending.last().map(key);
            let ready = smudge.pending.iter().take_while(|s| Some(key(s)) != newest).count();
            let ready: Vec<_> = smudge.pending.drain(..ready).collect();
            // a mark to go back to before them (see `rewind.rs`), a dual brush's second still to be
            // put together put together first, so that the mark holds the layer with it (see
            // `synthesis_due`): gone back to, the stroke would lay again without it
            if let Some(first) = ready.first() {
                if self.marks_in_place(first.2.time_ms) {
                    self.synthesize_due(gpu, encoder, params);
                }
                self.mark_in_place(encoder, device, first.2.time_ms);
            }
            self.lay_wet(gpu, encoder, (params, passes), &ready, style);
            if let Some(rewind) = self.smudge.as_mut().and_then(|s| s.rewind.as_mut()) {
                rewind.laid(ready.len());
            }
            return;
        }
        // a smudge of its own is laid a pass a display frame, as wet paint is; one picking up
        // behind it (a plugin brush engine's dabs) stamp by stamp from the layer as it is
        if picks.iter().all(Option::is_none) {
            let stamps: Vec<_> = instances.iter().zip(wet).zip(times).map(|((s, w), t)| (*s, *w, *t)).collect();
            self.lay_smudge(gpu, encoder, params, &stamps, style);
            return;
        }
        let brush = self.full_grain_bind(device, style).unwrap_or_else(|| self.brush_bind.clone());
        let full = IRect::from_size(self.width, self.height);
        let size = (self.width, self.height);
        let Some(smudge) = self.smudge.as_mut() else { return };
        let mut laid = Vec::new();
        // each of a symmetry's copies of the stroke in turn, carrying on from its own last stamp
        let order = by_copy(times);
        smudge.carries_for(times);
        for k in order {
            let (Some(s), Some(copy)) = (instances.get(k), times.get(k).map(|t| t.copy)) else { continue };
            let Some(carry) = smudge.carries.get_mut(copy) else { continue };
            let center = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
            let bbox = IRect::around(center, (s.radius + QUAD_REACH) * s.roundness.max(1.0) * std::f32::consts::SQRT_2)
                .intersect(full);
            if bbox.is_empty() || s.radius <= 0.0 {
                continue;
            }
            // the blur and the pull as far as this stamp's pressure takes them
            let [_, blur_by, blur_jitter_by, _, _, _, _, smudge_pull_by] = wet.get(k).copied().unwrap_or([1.0; 8]);
            carry.stamps = carry.stamps.saturating_add(1);
            // the blur, jitter only ever lowering it; a stamp picking up its own way, its own
            let pick_up = picks.get(k).copied().flatten();
            let blur = match pick_up {
                Some(p) if p.blur > 0.0 || p.sharpen > 0.0 => p.blur.clamp(0.0, 1.0),
                _ => {
                    style.blur
                        * blur_by
                        * (1.0 - style.blur_jitter * blur_jitter_by * unit_hash(carry.stamps.wrapping_add(7919)))
                }
            };
            // what the brush carries a pixel a cell, unless the stroke's first stamp is wider than
            // the grid; its middle at the stamp's pixel, and the cells the stamp reaches around it
            let reach = s.radius.max(0.5) + 1.0;
            if !carry.started {
                carry.scale = (reach / SMUDGE_REACH as f32).max(1.0);
            }
            let anchor = if carry.scale <= 1.0 { s.center.map(f32::floor) } else { s.center };
            let half = ((reach / carry.scale).ceil() as i32).clamp(1, SMUDGE_REACH);
            // a stamp picking up behind it reads where the last stamp lay, keeping nothing older;
            // one picking up from elsewhere, that far from its own place
            let pick = match pick_up {
                Some(PickUp { from: Some([x, y]), .. }) => [anchor[0] + x, anchor[1] + y],
                Some(p) if !p.here => carry.last_anchor.unwrap_or(anchor),
                _ => anchor,
            };
            let warp = pick_up.and_then(|p| p.warp);
            carry.last_anchor = Some(anchor);
            let (paint_rate, paint, dull, dull_weighted) = pick_up.map_or((0.0, style.color, 0.0, 0), |p| {
                let (dull, weighed) = p.dull.map_or((0.0, false), |(r, w)| (r.clamp(1e-3, 3.0), w));
                (p.paint_share.clamp(0.0, 1.0), p.paint.unwrap_or(style.color), dull, u32::from(weighed))
            });
            let uniform = SmudgeUniform {
                pull: if pick_up.is_some() {
                    0.0
                } else {
                    style.pull.clamp(0.0, 1.0).powf(PULL_POWER) * smudge_pull_by
                },
                pick,
                paint_rate,
                // an erasing brush mixes in clear paint, taking paint away; see-through paint as far
                // as it is opaque
                paint: match pick_up {
                    Some(p) if p.clear => [0.0; 4],
                    Some(p) if p.thin.is_finite() => [paint[0], paint[1], paint[2], 1.0 - p.thin.clamp(0.0, 1.0)],
                    _ => [paint[0], paint[1], paint[2], 1.0],
                },
                dull,
                dull_weighted,
                smear_over: u32::from(pick_up.is_some_and(|p| p.over)),
                kept: carry.kept,
                blur,
                anchor,
                scale: carry.scale,
                half,
                source_before: u32::from(style.wet_from_before || pick_up.is_some_and(|p| p.before)),
                warp_kind: warp.map_or(0, |w| w.kind as u32 + if w.nearest { 16 } else { 0 }),
                warp_shift: warp.map_or([0.0; 2], |w| w.shift),
                warp_amount: warp.map_or(0.0, |w| if w.amount.is_finite() { w.amount } else { 0.0 }),
                sharpen: pick_up.map_or(0.0, |p| if p.sharpen.is_finite() { p.sharpen.max(0.0) } else { 0.0 }),
                dither: dither_key(carry.stamps),
                ..smudge_uniform(s, style, bbox, size)
            };
            carry.started = true;
            carry.kept = if pick_up.is_some() { -1 } else { half };
            laid.push((uniform, bbox, blur > 0.0 || uniform.sharpen > 0.0, copy));
        }
        let pieces = self.smudged_pieces(laid);
        self.lay_pieces(gpu, encoder, params, &pieces, (&brush, None));
        // into a store: the stamps' heights after their paint, and the layer drawn from them
        if self.smudge.as_ref().is_some_and(|s| s.store.is_some()) {
            self.lay_store(device, encoder, &brush, (instances, picks), style);
        }
    }

    /// Smudges `stamps` (with their wet-mix scaling and places in the stroke) into the stroke's
    /// layer, a pass a display frame as wet paint is laid (see [`wet_pass`]): each stamp in turn
    /// picks up colour into what the brush carries and lays that down, picking up from the layer
    /// as the last pass left it, so that the stamps of one pass see each other only through what
    /// the brush carries. A pass goes on from one render to the next as its frame's stamps come.
    /// Each of a symmetry's copies of the stroke carries its own, its stamps of a pass laid in
    /// turn, all picking up from the layer as the last pass left it.
    fn lay_smudge(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        params: &mut UniformData,
        stamps: &[(StampInstance, [f32; 8], Paced)],
        style: &StrokeStyle,
    ) {
        if stamps.is_empty() {
            return;
        }
        let brush = self.full_grain_bind(&gpu.device, style).unwrap_or_else(|| self.brush_bind.clone());
        let full = IRect::from_size(self.width, self.height);
        let size = (self.width, self.height);
        let mut from = 0;
        while let Some(head) = stamps.get(from) {
            let key = wet_pass(head.2.time_ms, style.preview);
            let count = stamps.iter().skip(from).take_while(|s| wet_pass(s.2.time_ms, style.preview) == key).count();
            let group = stamps.get(from..from + count.max(1)).unwrap_or_default();
            from += group.len().max(1);
            let Some(smudge) = self.smudge.as_mut() else { return };
            let mut laid = Vec::new();
            let paced: Vec<Paced> = group.iter().map(|s| s.2).collect();
            smudge.carries_for(&paced);
            for (s, w, paced) in by_copy(&paced).into_iter().filter_map(|k| group.get(k)) {
                let Some(carry) = smudge.carries.get_mut(paced.copy) else { continue };
                let center = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
                let bbox =
                    IRect::around(center, (s.radius + QUAD_REACH) * s.roundness.max(1.0) * std::f32::consts::SQRT_2)
                        .intersect(full);
                if bbox.is_empty() || s.radius <= 0.0 {
                    continue;
                }
                // the blur and the pull as far as this stamp's pressure takes them
                let [_, blur_by, blur_jitter_by, _, _, _, _, smudge_pull_by] = *w;
                carry.stamps = carry.stamps.saturating_add(1);
                // the blur, jitter only ever lowering it
                let blur = style.blur
                    * blur_by
                    * (1.0 - style.blur_jitter * blur_jitter_by * unit_hash(carry.stamps.wrapping_add(7919)));
                // what the brush carries a pixel a cell, unless the stroke's first stamp is wider
                // than the grid; its middle at the stamp's pixel, and the cells the stamp reaches
                // around it
                let reach = s.radius.max(0.5) + 1.0;
                if !carry.started {
                    carry.scale = (reach / SMUDGE_REACH as f32).max(1.0);
                }
                let anchor = if carry.scale <= 1.0 { s.center.map(f32::floor) } else { s.center };
                let half = ((reach / carry.scale).ceil() as i32).clamp(1, SMUDGE_REACH);
                carry.last_anchor = Some(anchor);
                let uniform = SmudgeUniform {
                    pull: style.pull.clamp(0.0, 1.0).powf(PULL_POWER) * smudge_pull_by,
                    pick: anchor,
                    kept: carry.kept,
                    blur,
                    anchor,
                    scale: carry.scale,
                    half,
                    dither: dither_key(carry.stamps),
                    ..smudge_uniform(s, style, bbox, size)
                };
                carry.started = true;
                carry.kept = half;
                laid.push((uniform, bbox, blur > 0.0, paced.copy));
            }
            let mut pieces = self.smudged_pieces(laid);
            // the layer as the last pass left it where this one picks up (or, if that couldn't be
            // kept, as it is)
            let reach = pieces.iter().fold(IRect::EMPTY, |r, p| r.union(p.reach)).intersect(full);
            if let Some(origin) = self.smudge_pass_start(&gpu.device, encoder, key, reach) {
                for u in pieces.iter_mut().flat_map(|p| p.uniforms.iter_mut()) {
                    u.passed = 1;
                    u.pass_origin = origin;
                }
            }
            self.lay_pieces(gpu, encoder, params, &pieces, (&brush, None));
        }
    }

    /// Readies what pass `key`'s stamps pick up from, as far as `reach`: the layer as it is now, for
    /// a pass begun here; for one going on, as much more of it as the pass now reaches (none of it
    /// laid on yet: what the pass lays lies within what it reached). Where it is kept from, or none
    /// if it couldn't be (they then pick up from the layer as it is).
    fn smudge_pass_start(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        key: i64,
        reach: IRect,
    ) -> Option<[i32; 2]> {
        let (width, height) = (self.width, self.height);
        let smudge = self.smudge.as_mut()?;
        let layer = self.layers.get(&smudge.into)?;
        let kept = smudge.pass.filter(|p| p.0 == key && smudge.passed.is_some()).map(|p| p.1);
        let rect = kept.map_or(reach, |k| k.union(reach));
        if rect.is_empty() {
            return None;
        }
        if kept == Some(rect) {
            return Some([rect.x0, rect.y0]);
        }
        smudge.pass = None;
        let (w, h) = (rect.width(), rect.height());
        let fits = |t: &wgpu::Texture| t.width() >= w && t.height() >= h;
        // a pass going on keeps what it had where it had it; else the texture is kept for the next
        let mut into = None;
        if kept.is_some() || smudge.passed.as_ref().is_none_or(|(t, _)| !fits(t)) {
            // grown in steps, so a stroke that reaches further doesn't make one every frame
            let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let side = |n: u32, of: u32| n.next_multiple_of(256).min(of).max(n);
            let made = texture(device, "smudge pass", side(w, width), side(h, height), LAYER_FORMAT);
            if let Some(e) = pollster::block_on(invalid.pop()).or(pollster::block_on(memory.pop())) {
                log::error!("smudging: {e}");
                smudge.passed = None;
                return None;
            }
            let view = made.create_view(&wgpu::TextureViewDescriptor::default());
            into = Some((made, view));
        }
        let copy = |encoder: &mut wgpu::CommandEncoder, to: &wgpu::Texture| {
            encoder.copy_texture_to_texture(copy_at(&layer.texture, rect.x0, rect.y0), copy_at(to, 0, 0), extent(w, h));
        };
        match (into, kept) {
            (Some(made), Some(k)) => {
                copy(encoder, &made.0);
                if let Some((was, _)) = &smudge.passed {
                    let at = copy_at(&made.0, k.x0 - rect.x0, k.y0 - rect.y0);
                    encoder.copy_texture_to_texture(copy_at(was, 0, 0), at, extent(k.width(), k.height()));
                }
                smudge.passed = Some(made);
            }
            (Some(made), None) => {
                copy(encoder, &made.0);
                smudge.passed = Some(made);
            }
            (None, _) => copy(encoder, &smudge.passed.as_ref()?.0),
        }
        smudge.pass = Some((key, rect));
        Some([rect.x0, rect.y0])
    }

    /// Paint laid apart has been put together over `rect` (see [`Smudge::synthesized`]).
    fn note_synthesized(&mut self, rect: IRect) {
        if let Some(smudge) = self.smudge.as_mut() {
            smudge.synthesized = smudge.synthesized.union(rect.intersect(IRect::from_size(self.width, self.height)));
        }
    }

    /// A dual brush's paint laid in place put together with its second over `rect` (see
    /// `cs_synthesize`), and shown.
    fn synthesize(&mut self, gpu: &Gpu, encoder: &mut wgpu::CommandEncoder, params: &mut UniformData, rect: IRect) {
        let device = &gpu.device;
        let Some(&(style, dual, _)) = self.smudge.as_ref().and_then(|s| s.apart.as_ref()) else { return };
        let brush = self.full_grain_bind(device, &style).unwrap_or_else(|| self.brush_bind.clone());
        let pieces = self.synthesis(rect);
        if pieces.is_empty() {
            return;
        }
        self.note_synthesized(rect);
        let second = (dual != 0).then(|| self.second_stroke.get(device).1.clone());
        self.lay_pieces(gpu, encoder, params, &pieces, (&brush, second.as_ref()));
    }

    /// Puts together what is due (see `synthesis_due`).
    fn synthesize_due(&mut self, gpu: &Gpu, encoder: &mut wgpu::CommandEncoder, params: &mut UniformData) {
        let due = std::mem::replace(&mut self.synthesis_due, IRect::EMPTY);
        if !due.is_empty() {
            self.synthesize(gpu, encoder, params, due);
        }
    }

    /// The pieces putting together what is due (see `synthesis_due`), to lay before the
    /// paint's next stamps in their window.
    fn due_synthesis(&mut self) -> Vec<smudge::Piece> {
        let due = std::mem::replace(&mut self.synthesis_due, IRect::EMPTY);
        if due.is_empty() {
            return Vec::new();
        }
        self.note_synthesized(due);
        self.synthesis(due)
    }

    /// Whether a dual brush's second's stamps are put together with its paint's next stamps (see
    /// `synthesis_due`), else as they come: for tests comparing the two.
    #[doc(hidden)]
    pub fn join_synthesis(&mut self, on: bool) {
        self.joins_synthesis = on;
    }

    /// The pieces of [`Canvas::synthesize`] over `rect`: none without paint laid apart.
    fn synthesis(&self, rect: IRect) -> Vec<smudge::Piece> {
        let rect = rect.intersect(IRect::from_size(self.width, self.height));
        let Some(&(style, dual, dual_threshold)) = self.smudge.as_ref().and_then(|s| s.apart.as_ref()) else {
            return Vec::new();
        };
        if rect.is_empty() {
            return Vec::new();
        }
        let uniform = SmudgeUniform {
            mode: 1,
            dual,
            dual_threshold,
            grain_once: if grain_once(&style) { 1.0 } else { 0.0 },
            laid_apart: 2,
            ..smudge_uniform(&bytemuck::Zeroable::zeroed(), &style, rect, (self.width, self.height))
        };
        self.bands(smudge::Pipe::Synthesize, uniform, rect, (true, false), 0)
    }

    /// Lays wet paint, a pass a display frame (see [`wet_pass`]; at most [`WET_PASS_MOST`] stamps):
    /// `stamps` in order, with their wet-mix scaling and places in the stroke. Each pass works out
    /// what each of its stamps lays down from the layer as the pass finds it (see the shader's
    /// `cs_wet_plots`), then lays the stamps, each through its shape and grain.
    fn lay_wet(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        (params, passes): (&mut UniformData, &mut UniformData),
        stamps: &[(StampInstance, [f32; 8], Paced)],
        style: &StrokeStyle,
    ) {
        if stamps.is_empty() {
            return;
        }
        let device = &gpu.device;
        let size = (self.width, self.height);
        let full = IRect::from_size(self.width, self.height);
        let brush = self.full_grain_bind(device, style).unwrap_or_else(|| self.brush_bind.clone());
        let dual = self.smudge.as_ref().and_then(|s| s.apart.as_ref()).is_some_and(|a| a.1 != 0);
        let second = dual.then(|| self.second_stroke.get(device).1.clone());
        let Some(smudge) = self.smudge.as_ref() else { return };
        let grain_once = if grain_once(style) { 1.0 } else { 0.0 };
        let modulated = u32::from(smudge.keeps.amount && style.rendering == Rendering::Gradual);
        let laid_apart = u32::from(smudge.apart.is_some());
        // what its stamps change: the layer, unless laid apart (put together after), and what the
        // stroke keeps when it keeps any
        let changes = (laid_apart == 0, modulated == 1 || laid_apart == 1);
        let bbox_of = |s: &StampInstance| {
            let center = procraft_engine::geom::Vec2::new(s.center[0], s.center[1]);
            let bbox = IRect::around(center, (s.radius + QUAD_REACH) * s.roundness.max(1.0) * std::f32::consts::SQRT_2)
                .intersect(full);
            if s.radius <= 0.0 { IRect::EMPTY } else { bbox }
        };
        let mut changed = IRect::EMPTY;
        // (the second's newest stamps put together first, in the same window)
        let mut pieces = self.due_synthesis();
        let groups = |r: IRect| [r.width().div_ceil(8), r.height().div_ceil(8)];
        if style.wet_pull.is_none() {
            // dry paint laid in place: each stamp lays the paint itself, no pass of plots; listed a
            // lot at a time as a pass's stamps are, and laid in runs at once (each rounding as the
            // stamp it is of its copy of the stroke)
            let paced: Vec<Paced> = stamps.iter().map(|s| s.2).collect();
            let keys: Vec<u32> = self.smudge.as_mut().map_or_else(Vec::new, |smudge| {
                smudge.carries_for(&paced);
                let mut key = |copy: usize| {
                    let carry = smudge.carries.get_mut(copy)?;
                    carry.stamps = carry.stamps.saturating_add(1);
                    Some(dither_key(carry.stamps))
                };
                paced.iter().map(|p| key(p.copy).unwrap_or(0)).collect()
            });
            for (at, lot) in stamps.chunks(WET_PASS_MOST).enumerate() {
                let mut list: WetPass = bytemuck::Zeroable::zeroed();
                let mut own = Vec::with_capacity(lot.len());
                for (k, (s, _, _)) in lot.iter().enumerate() {
                    let bbox = bbox_of(s);
                    changed = changed.union(bbox);
                    let [r, g, b] = stamp_paint(s, style);
                    let uniform = SmudgeUniform {
                        mode: 1,
                        modulated,
                        grain_once,
                        count: 0,
                        laid_apart: laid_apart * 2,
                        paint: [r, g, b, 1.0],
                        dither: keys.get(at * WET_PASS_MOST + k).copied().unwrap_or(0),
                        ..smudge_uniform(s, style, bbox, size)
                    };
                    if let Some(slot) = list.stamps.get_mut(k) {
                        *slot = wet_stamp(&uniform, [0.0; 3], [r, g, b]);
                    }
                    own.push((uniform, bbox));
                }
                // stamps laid one by one (each a dispatch of its own), a band of rows at a time
                let one_by_one = |canvas: &Self, laid: &[(SmudgeUniform, IRect)], listed: u32| -> Vec<smudge::Piece> {
                    laid.iter()
                        .filter(|(_, bbox)| !bbox.is_empty())
                        .flat_map(|&(u, bbox)| canvas.bands(smudge::Pipe::Deposit, u, bbox, changes, listed))
                        .collect()
                };
                if self.stamp_by_stamp {
                    pieces.extend(one_by_one(self, &own, 0));
                    continue;
                }
                let listed = passes.push(&list);
                let boxes: Vec<(usize, IRect)> = own.iter().map(|(_, b)| *b).enumerate().collect();
                for (start, end, union) in deposit_runs(&boxes) {
                    let Some(&(head, _)) = own.get(start) else { continue };
                    if !self.fits_window(union) {
                        // a run reaching further than a window holds
                        pieces.extend(one_by_one(self, own.get(start..end).unwrap_or_default(), listed));
                        continue;
                    }
                    let run = [u32::try_from(start).unwrap_or(0), u32::try_from(end).unwrap_or(0), 0, 0];
                    pieces.push(smudge::Piece {
                        uniforms: vec![SmudgeUniform { run, bbox: [union.x0, union.y0, union.x1, union.y1], ..head }],
                        dispatches: vec![(smudge::Pipe::DepositRun, 0, groups(union))],
                        listed,
                        reach: union,
                        writes: union,
                        work: changes.0,
                        kept: changes.1,
                        // (dry paint carries nothing)
                        carry: 0,
                    });
                }
            }
            // paint laid apart put together right after, in the same window where it fits (the
            // layer, the paint as laid and the layer as it was are then copied in once a frame)
            if laid_apart == 1 {
                pieces.extend(self.synthesis(changed));
                self.note_synthesized(changed);
            }
            self.lay_pieces(gpu, encoder, params, &pieces, (&brush, second.as_ref()));
            return;
        }
        // what a pass of `group` reads and writes
        let pass_reach = |group: &[(StampInstance, [f32; 8], Paced)]| {
            group
                .iter()
                .fold(IRect::EMPTY, |r, (s, ..)| r.union(smudge::plot_reach(s, 1, None, full)).union(bbox_of(s)))
        };
        let mut from = 0;
        while let Some(head) = stamps.get(from) {
            // a display frame's stamps, each of a symmetry's copies' (the stroke's own first) laid
            // as passes of its own, the copies' passes in turn: each carries its own paint
            let key = wet_pass(head.2.time_ms, style.preview);
            let frame = stamps.iter().skip(from).take_while(|s| wet_pass(s.2.time_ms, style.preview) == key).count();
            let frame = stamps.get(from..from + frame.max(1)).unwrap_or_default();
            from += frame.len().max(1);
            let paced: Vec<Paced> = frame.iter().map(|s| s.2).collect();
            if let Some(smudge) = self.smudge.as_mut() {
                smudge.carries_for(&paced);
            }
            let mut copies: Vec<(usize, Vec<PacedStamp>)> = Vec::new();
            for k in by_copy(&paced) {
                let Some(stamp) = frame.get(k) else { continue };
                match copies.last_mut() {
                    Some((copy, list)) if *copy == stamp.2.copy => list.push(*stamp),
                    _ => copies.push((stamp.2.copy, vec![*stamp])),
                }
            }
            let mut laid = vec![0usize; copies.len()];
            while laid.iter().zip(&copies).any(|(done, (_, list))| *done < list.len()) {
                for ((copy, list), done) in copies.iter().zip(laid.iter_mut()) {
                    let Some(rest) = list.get(*done..).filter(|rest| !rest.is_empty()) else { continue };
                    // at most the most a pass takes, and a pass whose stamps reach further than a
                    // window holds laid as several
                    let count = rest.len().min(WET_PASS_MOST);
                    let count = smudge::longest(0, u32::try_from(count).unwrap_or(1), |_, n| {
                        self.fits_window(pass_reach(rest.get(..n as usize).unwrap_or_default()))
                    }) as usize;
                    let group = rest.get(..count.max(1)).unwrap_or_default();
                    *done += group.len().max(1);
                    let n = group.len();
                    let Some(carry) = self.smudge.as_mut().and_then(|s| s.carries.get_mut(*copy)) else { continue };
                    let first = carry.passes == 0;
                    // each plot as many texels a side as the pass's largest stamp is pixels across,
                    // halved until the pass's plots fit
                    let largest = group.iter().map(|s| s.0.radius).fold(0.0f32, f32::max);
                    let mut plot = ((2.0 * largest).ceil().max(4.0) as u32).min(WET_PLOT_MOST);
                    while plot > 4 && u64::from(plot * plot) * n as u64 > WET_PLOTS_TEXELS {
                        plot /= 2;
                    }
                    let carried = carry.plot.max(1);
                    let turn = carry.passes % 2;
                    let wet = |s: &StampInstance, bbox: IRect, index: u32| SmudgeUniform {
                        mode: 1,
                        modulated,
                        kept: if first { -1 } else { 0 },
                        grain_once,
                        laid_apart: laid_apart * 2,
                        alpha: (s.alpha * style.opacity * style.wetness).clamp(0.0, 1.0),
                        count: u32::try_from(n).unwrap_or(0),
                        plot,
                        index,
                        carried,
                        ..smudge_uniform(s, style, bbox, size)
                    };
                    // each stamp as the plots read it and as it lays itself, and its own uniform
                    let mut list: WetPass = bytemuck::Zeroable::zeroed();
                    let mut own = Vec::with_capacity(n);
                    for (k, (s, w, paced)) in group.iter().enumerate() {
                        let [grade_by, _, _, wet_jitter_by, charge_by, dilution_by, wet_pull_by, _] = *w;
                        // the mixture varies from stamp to stamp by the wetness jitter
                        let jitter = 1.0 - style.wet_jitter * wet_jitter_by * unit_hash(carry.stamps);
                        carry.stamps = carry.stamps.saturating_add(1);
                        // the paint runs out with the length the stroke has gone
                        let (mixture, pull) =
                            wet_mixture(style, paced.distance, jitter, s.more[3], dilution_by, charge_by);
                        let pull = pull * wet_pull_by;
                        let grade = (style.grade * grade_by).clamp(-1.0, 1.0);
                        let final_mixture = final_mixture(mixture, pull, grade, (k, n), first);
                        let [r, g, b] = stamp_paint(s, style);
                        let bbox = bbox_of(s);
                        let uniform = SmudgeUniform {
                            dither: dither_key(carry.stamps),
                            ..wet(s, bbox, u32::try_from(k).unwrap_or(0))
                        };
                        if let Some(slot) = list.stamps.get_mut(k) {
                            *slot = wet_stamp(&uniform, [pull, mixture, final_mixture], [r, g, b]);
                        }
                        own.push((uniform, bbox));
                    }
                    let listed = passes.push(&list);
                    carry.passes = carry.passes.saturating_add(1);
                    carry.plot = plot;
                    let Some(head) = group.first() else { continue };
                    // the pass's plots, carrying over from the plot the last pass kept (the two kept
                    // plots take turns), then each stamp laid from its plot
                    let plots = wet(&head.0, IRect::EMPTY, turn);
                    let mut piece = smudge::Piece {
                        uniforms: vec![plots],
                        dispatches: vec![(smudge::Pipe::WetPlots, 0, [plot.div_ceil(8), plot.div_ceil(8)])],
                        listed,
                        reach: pass_reach(group),
                        writes: IRect::EMPTY,
                        work: changes.0,
                        kept: changes.1,
                        carry: *copy,
                    };
                    for &(_, bbox) in &own {
                        changed = changed.union(bbox);
                        piece.writes = piece.writes.union(bbox);
                    }
                    if self.stamp_by_stamp {
                        for &(u, bbox) in own.iter().filter(|(_, bbox)| !bbox.is_empty()) {
                            piece.dispatches.push((smudge::Pipe::Deposit, piece.uniforms.len(), groups(bbox)));
                            piece.uniforms.push(u);
                        }
                    } else {
                        // the stamps laid from their plots in runs, each run at once
                        let boxes: Vec<(usize, IRect)> = own.iter().map(|(_, b)| *b).enumerate().collect();
                        for (start, end, union) in deposit_runs(&boxes) {
                            let Some(&(head, _)) = own.get(start) else { continue };
                            let run = [u32::try_from(start).unwrap_or(0), u32::try_from(end).unwrap_or(0), 0, 0];
                            let bbox = [union.x0, union.y0, union.x1, union.y1];
                            piece.dispatches.push((smudge::Pipe::DepositRun, piece.uniforms.len(), groups(union)));
                            piece.uniforms.push(SmudgeUniform { run, bbox, ..head });
                        }
                    }
                    if self.fits_window(piece.reach) {
                        pieces.push(piece);
                    } else {
                        // one stamp reaching further than a window holds (a pass of more is cut): its
                        // plot made a block of texels at a time, then the stamp laid a band of rows at
                        // a time
                        pieces.extend(self.wet_stamp_pieces(&head.0, piece, changes));
                    }
                }
            }
        }
        if laid_apart == 1 {
            pieces.extend(self.synthesis(changed));
            self.note_synthesized(changed);
        }
        self.lay_pieces(gpu, encoder, params, &pieces, (&brush, second.as_ref()));
    }

    /// Ends a smudge stroke: one undo step with the pixels it changed, or (`cancel`) puts the
    /// layer back as it was.
    fn finish_smudge(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        bounds: IRect,
        cancel: bool,
    ) {
        if self.smudge.as_ref().is_none_or(|s| !self.layers.contains_key(&s.layer)) {
            self.smudge = None;
            return;
        }
        let rect = bounds.intersect(self.full());
        if cancel || rect.is_empty() {
            if cancel {
                self.smudge_put_back(encoder);
                self.dirty = self.full();
            }
            // a store it made for nothing goes again
            if let Some(smudge) = self.smudge.take()
                && let Some(made) = smudge.store.and_then(|s| s.made)
            {
                self.swap_stores(vec![(smudge.layer, made)]);
            }
            return;
        }
        let undo = || {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("undo"),
                size: extent(rect.width(), rect.height()),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: LAYER_FORMAT,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let texture = undo();
        self.smudge_before(encoder, rect, &texture);
        // into a store: the layer and the height as they were too
        let also: Vec<(LayerId, wgpu::Texture)> = self
            .smudge_also()
            .into_iter()
            .enumerate()
            .map(|(k, id)| {
                let texture = undo();
                self.smudge_before_of(encoder, rect, &texture, Some(k));
                (id, texture)
            })
            .collect();
        let Some(smudge) = self.smudge.take() else { return };
        let mut pixels = vec![Snapshot::on_gpu(smudge.into, rect, texture)];
        pixels.extend(also.into_iter().map(|(id, texture)| Snapshot::on_gpu(id, rect, texture)));
        let stores = smudge.store.and_then(|s| s.made).map(|before| (smudge.layer, before)).into_iter().collect();
        self.push_step(Step { made: 0, name: None, doc: None, pixels, selection: None, flip: None, stores });
    }

    fn commit(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        stroke: ActiveStroke,
    ) {
        let rect = stroke.bounds.intersect(self.full());
        // laid only within part of the layer (never one laid in place: it has changed it already)
        let rect = stroke.within.filter(|_| !stroke.style.in_place()).map_or(rect, |w| rect.intersect(w));
        let within = self.within.take();
        if !rect.is_empty() && self.layers.contains_key(&stroke.layer) {
            // what the stroke can change: its bounds, or only the rectangles it was said to reach
            let parts = within.unwrap_or_else(|| vec![rect]);
            let pixels: Vec<Snapshot> =
                parts.iter().filter_map(|r| self.snapshot(device, encoder, stroke.layer, r.intersect(rect))).collect();
            if !pixels.is_empty() {
                self.push_step(Step {
                    made: 0,
                    name: None,
                    doc: None,
                    pixels,
                    selection: None,
                    flip: None,
                    stores: Vec::new(),
                });
            }
            let opacity = stroke.style.opacity.clamp(0.0, 1.0);
            let scaled = self.scaled.map_or([1.0, 0.0, 0.0, 0.0], |([x, y], k)| [k, x, y, 0.0]);
            let paper = self.paper_look();
            let locked = stroke.style.preserve_alpha;
            let burns = stroke.style.burnt_edges > 0.0 && !stroke.style.preview;
            // a dual brush's: its second's texture read too (the stroke has ended: told here)
            let second = if stroke.second.is_some() { self.second_stroke.get(device).1 } else { &self.stroke_view };
            let stroke_view = &self.stroke_view;
            let quad = |layer: &wgpu::TextureView| {
                let views = [layer, stroke_view, stroke_view, stroke_view, stroke_view, second, stroke_view];
                let grain = self.grain_view_of(&stroke.style);
                quad_bind(device, &self.pipelines.quad_layout, views, grain, &self.grain_sampler, &self.paper_view)
            };
            let laid = stroke.style.tool == StrokeTool::Laid;
            match (stroke.style.tool, laid || locked || stroke.style.blend != 0 || burns || stroke.style.luminance) {
                (StrokeTool::Paint | StrokeTool::Laid, true) => {
                    // recolour where the layer has alpha, or blend by a mode or burn edges (which
                    // read the layer): into scratch, then back
                    let offset = uniforms.push(
                        &LayerUniform {
                            opacity: 1.0,
                            stroke_mode: match (laid, locked) {
                                (true, _) => self.laid_mode(),
                                (_, true) => STROKE_PAINT_LOCKED,
                                _ => STROKE_PAINT,
                            },
                            stroke_opacity: opacity,
                            scaled,
                            ..Default::default()
                        }
                        .with_grain(Some(&stroke.style))
                        .with_paper(true, paper)
                        .with_dual(Some(&stroke)),
                    );
                    if let Some(layer) = self.layers.get(&stroke.layer) {
                        let bind = quad(&layer.view);
                        let (scratch, scratch_view) = self.scratch.get(device);
                        let mut pass = render_pass(encoder, "commit locked", scratch_view, wgpu::LoadOp::Load);
                        pass.set_pipeline(&self.pipelines.commit_locked);
                        scissor(&mut pass, rect);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                        pass.draw(0..3, 0..1);
                        drop(pass);
                        encoder.copy_texture_to_texture(
                            copy_at(scratch, rect.x0, rect.y0),
                            copy_at(&layer.texture, rect.x0, rect.y0),
                            extent(rect.width(), rect.height()),
                        );
                    }
                }
                (tool, _) => {
                    let offset = uniforms.push(
                        &LayerUniform { opacity: 1.0, stroke_opacity: opacity, scaled, ..Default::default() }
                            .with_grain(Some(&stroke.style))
                            .with_paper(true, paper)
                            .with_dual(Some(&stroke)),
                    );
                    let dual =
                        (stroke.second.is_some() || stroke.style.full_grain.is_some()).then(|| quad(&self.stroke_view));
                    if let Some(layer) = self.layers.get(&stroke.layer) {
                        let mut pass = render_pass(encoder, "commit", &layer.view, wgpu::LoadOp::Load);
                        pass.set_pipeline(match tool {
                            StrokeTool::Paint | StrokeTool::Smudge | StrokeTool::Laid => &self.pipelines.commit_paint,
                            StrokeTool::Erase => &self.pipelines.commit_erase,
                        });
                        scissor(&mut pass, rect);
                        pass.set_bind_group(0, dual.as_ref().unwrap_or(&self.stroke_bind), &[]);
                        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                        pass.draw(0..3, 0..1);
                    }
                }
            }
        }
        drop(render_pass(encoder, "stroke clear", &self.stroke_view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)));
        self.clear_built_up(encoder, &self.stroke);
        self.dirty = self.dirty.union(rect);
    }

    /// Before layers are blended into `lower` (the layer, and its opacity): each of `masks`
    /// applied to its layer, and `lower` made as it showed: through its mask and at its opacity,
    /// or, with `drop_lower` (it was hidden), its pixels let go. Returns what the step keeps: each
    /// layer changed so whole as it was (once each: a second copy would put back a changed one),
    /// else `lower` where the merge can change it (`within`; nothing for an empty box).
    #[allow(clippy::too_many_arguments)]
    fn before_merge(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        (lower, opacity): (LayerId, f32),
        masks: &[(LayerId, LayerId)],
        drop_lower: bool,
        within: Option<IRect>,
    ) -> Vec<Snapshot> {
        let mut pixels: Vec<Snapshot> = masks
            .iter()
            .filter(|&&(layer, _)| layer != lower)
            .filter_map(|&(layer, mask)| self.masked_in_place(device, encoder, uniforms, layer, mask))
            .collect();
        let lower_mask = masks.iter().find(|&&(layer, _)| layer == lower).map(|&(_, mask)| mask);
        let opacity = opacity.clamp(0.0, 1.0);
        if drop_lower || lower_mask.is_some() || opacity < 1.0 {
            pixels.extend(self.snapshot(device, encoder, lower, self.full()));
            if drop_lower {
                if let Some(layer) = self.layers.get(&lower) {
                    let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                    drop(render_pass(encoder, "hidden let go", &layer.view, clear));
                }
            } else {
                self.redraw_in_place(device, encoder, uniforms, lower, lower_mask, opacity);
            }
        } else {
            pixels.extend(self.snapshot(device, encoder, lower, within.unwrap_or(self.full())));
        }
        pixels
    }

    /// Layer `upper` of `doc` blended into layer `lower` with its opacity, mode and clipping: a
    /// layer clipped to `lower` as in their clipping group (onto it as if it were opaque, its
    /// alpha kept), one clipped to the same base as `lower` as it is (clipped with `lower` after),
    /// one clipped elsewhere through its base's alpha.
    fn blend_layer_into(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        doc: &Document,
        upper: LayerId,
        lower: LayerId,
    ) -> Option<()> {
        let settings = doc.layer(upper)?;
        let base = doc.clip_base(upper);
        let clipped = match base {
            None => CLIP_NONE,
            Some(b) if b == lower => CLIP_ATOP,
            Some(b) if doc.clip_base(lower) == Some(b) => CLIP_NONE,
            Some(_) => CLIP_BY_BASE,
        };
        let clip = base.filter(|_| clipped == CLIP_BY_BASE).and_then(|id| self.layers.get(&id));
        let up = self.layers.get(&upper)?;
        let uniform = LayerUniform {
            opacity: if settings.visible { settings.opacity.clamp(0.0, 1.0) } else { 0.0 },
            blend: settings.blend.id(),
            clipped,
            ..Default::default()
        };
        self.blend_down(device, encoder, uniforms, &up.view, clip.map(|c| &c.view), uniform, lower)
    }

    /// The clipping group of `base` of `doc` and the layers clipped to it (`clipped`, their masks
    /// applied already) composited as they show, and blended into layer `into` with the base's
    /// opacity and mode.
    #[allow(clippy::too_many_arguments)]
    fn draw_clip_group_onto(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        doc: &Document,
        base: LayerId,
        clipped: &[LayerId],
        into: LayerId,
    ) -> Option<()> {
        let settings = doc.layer(base)?;
        let base_view = &self.layers.get(&base)?.view;
        let full = self.full();
        let none = &self.stroke_view;
        let (texture, view) = self.clip_group.get(device);
        let inner = Stack { first: (texture, view), second: Second::OnDemand(&self.clip_group_second, device) };
        let mut at = 0;
        let written = LayerUniform { clipped: CLIP_BASE, ..Default::default() };
        self.draw_onto(
            device,
            encoder,
            uniforms,
            full,
            base_view,
            None,
            none,
            written,
            BlendMode::Normal,
            &inner,
            &mut at,
        );
        for &id in clipped {
            let Some((layer, gpu_layer)) = doc.layer(id).zip(self.layers.get(&id)) else { continue };
            if !layer.visible {
                continue;
            }
            let uniform = LayerUniform {
                opacity: layer.opacity.clamp(0.0, 1.0),
                blend: layer.blend.id(),
                clipped: CLIP_ATOP,
                ..Default::default()
            };
            self.draw_onto(
                device,
                encoder,
                uniforms,
                full,
                &gpu_layer.view,
                None,
                none,
                uniform,
                layer.blend,
                &inner,
                &mut at,
            );
        }
        let view = if at == 0 { view } else { inner.second().1 };
        let uniform = LayerUniform {
            opacity: if settings.visible { settings.opacity.clamp(0.0, 1.0) } else { 0.0 },
            blend: settings.blend.id(),
            ..Default::default()
        };
        self.blend_down(device, encoder, uniforms, view, None, uniform, into)
    }

    /// `upper` blended into layer `lower` (through `clip`, as `uniform` says), by way of the
    /// scratch texture.
    #[allow(clippy::too_many_arguments)]
    fn blend_down(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        upper: &wgpu::TextureView,
        clip: Option<&wgpu::TextureView>,
        uniform: LayerUniform,
        lower: LayerId,
    ) -> Option<()> {
        let low = self.layers.get(&lower)?;
        let offset = uniforms.push(&uniform);
        let bind = self.quad(device, [upper, &self.stroke_view, clip.unwrap_or(&self.stroke_view), &low.view]);
        let (scratch, scratch_view) = self.scratch.get(device);
        let mut pass = render_pass(encoder, "merge", scratch_view, wgpu::LoadOp::Load);
        pass.set_pipeline(&self.pipelines.blend);
        pass.set_bind_group(0, &bind, &[]);
        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        encoder.copy_texture_to_texture(
            copy_at(scratch, 0, 0),
            copy_at(&low.texture, 0, 0),
            extent(self.width, self.height),
        );
        Some(())
    }

    /// Layer `layer` multiplied by mask `mask` (its brightness), by way of the scratch texture;
    /// returns what the layer was.
    fn masked_in_place(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        layer: LayerId,
        mask: LayerId,
    ) -> Option<Snapshot> {
        let snapshot = self.snapshot(device, encoder, layer, self.full());
        self.redraw_in_place(device, encoder, uniforms, layer, Some(mask), 1.0)?;
        snapshot
    }

    /// Layer `layer` drawn again in place through `mask` (its brightness), if any, and at
    /// `opacity`, by way of the scratch texture.
    fn redraw_in_place(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        layer: LayerId,
        mask: Option<LayerId>,
        opacity: f32,
    ) -> Option<()> {
        let target = self.layers.get(&layer)?;
        let none = &self.stroke_view;
        let mask_view = match mask {
            Some(m) => Some(&self.layers.get(&m)?.view),
            None => None,
        };
        let masked = if mask_view.is_some() { 1.0 } else { 0.0 };
        let offset = uniforms.push(&LayerUniform { opacity, masked, ..Default::default() });
        let bind = self.quad_masked(device, [&target.view, none, none, none], mask_view.unwrap_or(none), none);
        let (scratch, scratch_view) = self.scratch.get(device);
        let mut pass = render_pass(encoder, "redraw", scratch_view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
        pass.set_pipeline(&self.pipelines.layer);
        pass.set_bind_group(0, &bind, &[]);
        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
        pass.draw(0..3, 0..1);
        drop(pass);
        encoder.copy_texture_to_texture(
            copy_at(scratch, 0, 0),
            copy_at(&target.texture, 0, 0),
            extent(self.width, self.height),
        );
        Some(())
    }

    /// Group `group` of `doc` composited and copied into layer `into` (a new layer).
    fn flatten(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        doc: &Document,
        group: LayerId,
        into: LayerId,
    ) -> Option<()> {
        let full = self.full();
        self.composite_group(device, doc, encoder, uniforms, full, group)?;
        let (textures, _) = self.groups.get(doc.depth(group))?;
        let target = self.layers.get(&into)?;
        encoder.copy_texture_to_texture(
            copy_at(&textures[0], 0, 0),
            copy_at(&target.texture, 0, 0),
            extent(self.width, self.height),
        );
        Some(())
    }

    /// Group `group` of `doc` composited and blended into layer `into` with the group's opacity
    /// and mode.
    fn draw_group_onto(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        doc: &Document,
        group: LayerId,
        into: LayerId,
    ) -> Option<()> {
        let settings = doc.layer(group)?;
        let view = self.composite_group(device, doc, encoder, uniforms, self.full(), group)?;
        let uniform = LayerUniform {
            opacity: if settings.visible { settings.opacity.clamp(0.0, 1.0) } else { 0.0 },
            blend: settings.blend.id(),
            ..Default::default()
        };
        self.blend_down(device, encoder, uniforms, view, None, uniform, into)
    }

    /// Makes sure there is a pair of group textures for each of `depth` levels.
    fn make_groups(&mut self, device: &wgpu::Device, depth: usize) {
        while self.groups.len() < depth {
            let textures = [
                texture(device, "group", self.width, self.height, LAYER_FORMAT),
                texture(device, "group 2", self.width, self.height, LAYER_FORMAT),
            ];
            let views = [
                textures[0].create_view(&wgpu::TextureViewDescriptor::default()),
                textures[1].create_view(&wgpu::TextureViewDescriptor::default()),
            ];
            self.groups.push((textures, views));
        }
    }

    /// Copies a region of a layer aside.
    fn snapshot(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        id: LayerId,
        rect: IRect,
    ) -> Option<Snapshot> {
        let layer = self.layers.get(&id)?;
        let rect = rect.intersect(self.full());
        if rect.is_empty() {
            return None;
        }
        // the whole layer: into a texture let go, if one is kept, else one that can be kept when
        // this step is let go in turn
        if rect == self.full() {
            let texture =
                self.take_spare().unwrap_or_else(|| texture(device, "undo", self.width, self.height, LAYER_FORMAT));
            encoder.copy_texture_to_texture(
                copy_at(&layer.texture, 0, 0),
                copy_at(&texture, 0, 0),
                extent(self.width, self.height),
            );
            return Some(Snapshot::on_gpu(id, rect, texture));
        }
        Some(Snapshot::on_gpu(id, rect, region_copy(device, encoder, &layer.texture, rect)))
    }

    /// Applies an undo or redo step and returns its inverse: the pixels and document it replaced.
    fn apply_step(&mut self, gpu: &Gpu, encoder: &mut wgpu::CommandEncoder, doc: &mut Document, step: Step) -> Step {
        let device = &gpu.device;
        let made = step.made;
        let name = step.name.clone();
        let step_flip = step.flip;
        let stores = self.swap_stores(step.stores);
        let mut pixels = Vec::with_capacity(step.pixels.len());
        // what the history's textures hold changes: packing under way reads what they held
        self.history_generation = self.history_generation.wrapping_add(1);
        for s in step.pixels {
            // (a step's pixels kept compressed are back on the GPU by now: see `Canvas::unpacked`)
            let Some(texture) = s.texture().cloned() else {
                log::error!("an undo step's pixels couldn't be brought back");
                continue;
            };
            self.restore_all(gpu, [s.layer], true);
            let rect = s.rect.intersect(self.full());
            if let Some(layer) = self.layers.get(&s.layer).filter(|_| rect == s.rect && !rect.is_empty()) {
                // swapped through the scratch texture: the layer's pixels there go into the step's
                // own texture as the step back, nothing made
                let (scratch, _) = self.scratch.get(device);
                let size = extent(rect.width(), rect.height());
                encoder.copy_texture_to_texture(
                    copy_at(&layer.texture, rect.x0, rect.y0),
                    copy_at(scratch, 0, 0),
                    size,
                );
                encoder.copy_texture_to_texture(
                    copy_at(&texture, 0, 0),
                    copy_at(&layer.texture, rect.x0, rect.y0),
                    size,
                );
                encoder.copy_texture_to_texture(copy_at(scratch, 0, 0), copy_at(&texture, 0, 0), size);
                pixels.push(s);
            } else if let Some(layer) = self.layers.get(&s.layer) {
                if let Some(current) = self.snapshot(device, encoder, s.layer, s.rect) {
                    pixels.push(current);
                }
                encoder.copy_texture_to_texture(
                    copy_at(&texture, 0, 0),
                    copy_at(&layer.texture, s.rect.x0, s.rect.y0),
                    extent(s.rect.width(), s.rect.height()),
                );
            }
            self.dirty = self.dirty.union(rect);
        }
        let replaced = step.doc.map(|before| Box::new(std::mem::replace(doc, *before)));
        if let Some(replaced) = &replaced {
            // no layer it numbered numbered again: its pixels may still be held for redo
            doc.keep_ids_from(replaced);
            // the layer shown alone as it was (showing one alone is a step of its own), if it
            // is still there
            doc.solo = doc.solo.filter(|s| doc.layer(*s).is_some());
            self.dirty = self.full();
        }
        let selection = step.selection.map(|before| {
            let now = self.selection.take().map(|s| s.coverage);
            self.put_selection(device, &gpu.queue, before.map(std::borrow::Cow::Owned));
            now
        });
        // put back last first, so pixels that several snapshots cover end as the first left them
        pixels.reverse();
        if let Some((layers, horizontal)) = &step_flip {
            self.restore_all(gpu, layers.iter().copied(), true);
            self.encode_flip(device, encoder, layers, *horizontal);
            self.dirty = self.full();
        }
        Step { made, name, doc: replaced, pixels, selection, flip: step_flip, stores }
    }

    /// Draws layer `id` inverted within `rect`, from its copy there in the scratch texture.
    fn encode_invert(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, id: LayerId, rect: IRect) {
        let Some(layer) = self.layers.get(&id) else { return };
        let (scratch, scratch_view) = self.scratch.get(device);
        encoder.copy_texture_to_texture(
            copy_at(&layer.texture, rect.x0, rect.y0),
            copy_at(scratch, rect.x0, rect.y0),
            extent(rect.width(), rect.height()),
        );
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("invert"),
            layout: &self.pipelines.bounds_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(scratch_view) }],
        });
        let mut pass = render_pass(encoder, "invert", &layer.view, wgpu::LoadOp::Load);
        scissor(&mut pass, rect);
        pass.set_pipeline(&self.pipelines.invert);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Draws `layers` mirrored (across when `horizontal`, else down) into themselves.
    fn encode_flip(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        layers: &[LayerId],
        horizontal: bool,
    ) {
        let pipeline = if horizontal { &self.pipelines.flip_across } else { &self.pipelines.flip_down };
        // each layer drawn mirrored from a copy of itself in the scratch texture (a pass
        // can't read what it draws into), one after another
        let (scratch, scratch_view) = self.scratch.get(device);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("flip"),
            layout: &self.pipelines.bounds_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(scratch_view) }],
        });
        for id in layers {
            let Some(layer) = self.layers.get(id) else { continue };
            encoder.copy_texture_to_texture(
                copy_at(&layer.texture, 0, 0),
                copy_at(scratch, 0, 0),
                extent(self.width, self.height),
            );
            let mut pass = render_pass(encoder, "flip", &layer.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    /// Draws the layer being edited from its copy through `filter`, kept to the selection.
    fn filter(&mut self, gpu: &Gpu, encoder: &mut wgpu::CommandEncoder, uniforms: &mut UniformData, filter: Filter) {
        let Some(t) = &self.transforming else { return };
        let Some(layer) = self.layers.get(&t.layer) else { return };
        let (w, h) = (self.width as f32, self.height as f32);
        let full = [w, h, if t.masked { 1.0 } else { 0.0 }, if self.filter_keeps_alpha { 1.0 } else { 0.0 }];
        let values = |a: [f32; 4], b: [f32; 4]| FilterUniform { a, b, size: full, c: [0.0; 4] };
        // most adjustments are one pass from the copy into the layer
        let (pass, uniform) = match filter {
            Filter::Hsb { hue, saturation, brightness } => {
                ("fs_hsb", values([hue, saturation, brightness, 0.0], [0.0; 4]))
            }
            Filter::Sharpen { amount } => ("fs_sharpen", values([amount, 0.0, 0.0, 0.0], [0.0; 4])),
            Filter::Noise { amount, frequency, octaves, turbulence, kind, multi, added } => {
                let flags = [kind.min(2) as f32, f32::from(u8::from(multi)), f32::from(u8::from(added)), 0.0];
                ("fs_noise", values([amount, frequency, octaves.clamp(1, 8) as f32, turbulence], flags))
            }
            Filter::Motion { along: [x, y] } => {
                let count = (x.hypot(y)).clamp(1.0, 128.0);
                ("fs_streak", values([x, y, count, 1.0], [0.0; 4]))
            }
            Filter::Zoom { centre: [x, y], amount, toward: [tx, ty] } => {
                ("fs_zoom", values([amount, 0.0, 0.0, 0.0], [x, y, tx, ty]))
            }
            Filter::Chromatic { centre: [x, y], amount, displace, offset: [ox, oy], blur, falloff, transparency } => {
                // displaced, the centre's place carries the offset and the amount says so
                let (b, a) = if displace { ([ox, oy, -1.0, 0.0], 0.0) } else { ([x, y, 0.0, 0.0], amount) };
                ("fs_chroma", values([a, blur, falloff, transparency], b))
            }
            Filter::Halftone { pitch, kind } => {
                ("fs_halftone", values([pitch.max(2.0), kind.min(2) as f32, 0.0, 0.0], [0.0; 4]))
            }
            Filter::Blur { sigma } => ("fs_up", values([0.0; 4], [sigma, 0.0, 0.0, 0.0])),
            Filter::Bloom { sigma, amount, threshold, transition, burn } => {
                ("fs_bloom", values([amount, threshold, transition, burn], [sigma, 0.0, 0.0, 0.0]))
            }
            Filter::Curves => ("fs_curves", values([0.0; 4], [0.0; 4])),
            Filter::Liquify { amount } => {
                let [across, down] = self.liquify.as_ref().map_or([1.0; 2], |l| l.scale);
                ("fs_liquified", values([amount, across, down, 0.0], [0.0; 4]))
            }
            Filter::Clone { offset: [x, y] } => ("fs_clone", values([x, y, 0.0, 0.0], [0.0; 4])),
            Filter::Glitch { kind, amount, values: [v0, v1, v2], zoom, seed } => {
                ("fs_glitch", values([kind.min(3) as f32, amount, v0, v1], [v2, zoom, seed, 0.0]))
            }
            Filter::GradientMap { amount } => ("fs_gradient", values([amount, 0.0, 0.0, 0.0], [0.0; 4])),
            Filter::ColorBalance { shadows: [s0, s1, s2], midtones: [m0, m1, m2], highlights: [h0, h1, h2] } => (
                "fs_balance",
                FilterUniform { a: [s0, s1, s2, 0.0], b: [m0, m1, m2, 0.0], size: full, c: [h0, h1, h2, 0.0] },
            ),
        };
        let blurred = match filter {
            Filter::Blur { sigma } | Filter::Bloom { sigma, .. } => self.blur_copy(gpu, encoder, uniforms, sigma),
            _ => None,
        };
        // liquify in integers shows the layer through its field's bits
        let bits = self.pipelines.fragments.as_ref().and_then(|f| f.liquify.as_ref()).map(|l| &l.shown);
        let pipeline = match (filter, bits) {
            (Filter::Liquify { .. }, Some(shown)) if self.liquifies_in_integers() => Some(shown),
            _ => self.pipelines.filters.get(pass),
        };
        let Some(pipeline) = pipeline else { return };
        let offset = uniforms.push(&uniform);
        // the last pass reads the copy, or the blurred copy, and takes the selection from the edit
        let source = blurred.as_ref().map(|view| self.adjustment_bind(&gpu.device, view, t.masked));
        let mut out = render_pass(encoder, "adjustment", &layer.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
        out.set_pipeline(pipeline);
        out.set_bind_group(0, source.as_ref().unwrap_or(&t.bind), &[]);
        out.set_bind_group(1, &self.uniform_bind, &[offset]);
        // liquify reads its field where the others read the table
        let last = match (filter, &self.liquify) {
            (Filter::Liquify { .. }, Some(field)) => &field.bind,
            _ => &t.before_bind,
        };
        out.set_bind_group(2, last, &[]);
        out.draw(0..3, 0..1);
        drop(out);
        // liquify pushes what is edited along with it (a layer's mask) the same way
        if let (Filter::Liquify { .. }, Some(field)) = (filter, &self.liquify) {
            for more in &self.transform_more {
                let Some(target) = self.layers.get(&more.layer) else { continue };
                let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                let mut along = render_pass(encoder, "liquify along", &target.view, clear);
                along.set_pipeline(pipeline);
                along.set_bind_group(0, &more.bind, &[]);
                along.set_bind_group(1, &self.uniform_bind, &[offset]);
                along.set_bind_group(2, &field.bind, &[]);
                along.draw(0..3, 0..1);
            }
        }
        self.dirty = self.full();
    }

    /// Closes the liquify field's open step (see [`Canvas::liquify_mark`]).
    fn mark_field(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder) {
        let most = self.history_most() / 2;
        let Some(field) = self.liquify.as_mut() else { return };
        let (w, h) = (field.texture.width(), field.texture.height());
        let area = std::mem::replace(&mut field.changed, IRect::EMPTY).intersect(IRect::from_size(w, h));
        let format = field.texture.format();
        // what was there before is the marked field's; the marked field then follows the field
        let pixels = (!area.is_empty()).then(|| {
            let before = texture(device, "liquify step", area.width(), area.height(), format);
            let size = extent(area.width(), area.height());
            encoder.copy_texture_to_texture(copy_at(&field.marked, area.x0, area.y0), before.as_image_copy(), size);
            encoder.copy_texture_to_texture(
                copy_at(&field.texture, area.x0, area.y0),
                copy_at(&field.marked, area.x0, area.y0),
                size,
            );
            before
        });
        field.undo.push(FieldStep { area, pixels });
        field.redo.clear();
        let per_pixel = u64::from(format.block_copy_size(None).unwrap_or(8));
        let mut bytes: u64 = field.undo.iter().map(|s| s.bytes(per_pixel)).sum();
        while field.undo.len() > MAX_UNDO || (bytes > most && field.undo.len() > 1) {
            let dropped = field.undo.remove(0);
            bytes = bytes.saturating_sub(dropped.bytes(per_pixel));
        }
    }

    /// Takes the liquify field's open step back (see [`Canvas::liquify_take_back`]): where it
    /// changed, the field as it was marked.
    fn take_back_field(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let Some(field) = self.liquify.as_mut() else { return };
        let (w, h) = (field.texture.width(), field.texture.height());
        let area = std::mem::replace(&mut field.changed, IRect::EMPTY).intersect(IRect::from_size(w, h));
        if !area.is_empty() {
            encoder.copy_texture_to_texture(
                copy_at(&field.marked, area.x0, area.y0),
                copy_at(&field.texture, area.x0, area.y0),
                extent(area.width(), area.height()),
            );
        }
        self.dirty = self.full();
    }

    /// The liquify field's last closed step undone (`undo`), or the last undone done again: the
    /// part it changed swapped with how it was on the step's other side.
    fn liquify_history(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, undo: bool) {
        let Some(field) = self.liquify.as_mut() else { return };
        let step = if undo { field.undo.pop() } else { field.redo.pop() };
        let Some(FieldStep { area, pixels }) = step else { return };
        let format = field.texture.format();
        let pixels = pixels.map(|other| {
            let now = texture(device, "liquify step", area.width(), area.height(), format);
            let size = extent(area.width(), area.height());
            encoder.copy_texture_to_texture(copy_at(&field.texture, area.x0, area.y0), now.as_image_copy(), size);
            encoder.copy_texture_to_texture(other.as_image_copy(), copy_at(&field.texture, area.x0, area.y0), size);
            encoder.copy_texture_to_texture(other.as_image_copy(), copy_at(&field.marked, area.x0, area.y0), size);
            now
        });
        let swapped = FieldStep { area, pixels };
        if undo {
            field.redo.push(swapped);
        } else {
            field.undo.push(swapped);
        }
        self.dirty = self.full();
    }

    /// A step of the liquify brush: `stamps` added up over the part of the field they reach, the
    /// field there carried along by that and `keep` of it left. No stamps: the whole field.
    fn liquify_step(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        stamps: &[LiquifyStamp],
        keep: f32,
    ) {
        // the part the stamps reach is the open undo step's, in floats or integers alike
        let to_i32 = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        if let Some(field) = self.liquify.as_mut() {
            let size = (field.texture.width(), field.texture.height());
            let [x0, y0, x1, y1] = liquify_reach(stamps, size, field.scale);
            if x1 > x0 && y1 > y0 {
                field.changed = field.changed.union(IRect::new(to_i32(x0), to_i32(y0), to_i32(x1), to_i32(y1)));
            }
        }
        // where the GPU can't draw into floats, in integers holding their bits
        if self.liquifies_in_integers() {
            self.liquify_step_in_integers(gpu, encoder, uniforms, stamps, keep);
            return;
        }
        let device = &gpu.device;
        let (canvas_w, canvas_h) = (self.width as f32, self.height as f32);
        let chosen = self.selection.as_ref().map(|s| &s.view);
        let pipelines = Arc::clone(&self.pipelines);
        let Some(pipes) = pipelines.liquify.as_ref() else { return };
        let Some(field) = self.liquify.as_mut() else { return };
        let (width, height) = (field.texture.width(), field.texture.height());
        let [across, down] = field.scale;
        let [x0, y0, x1, y1] = liquify_reach(stamps, (width, height), field.scale);
        let (area_w, area_h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        if area_w == 0 || area_h == 0 {
            return;
        }
        let scratch = match field.scratch.take() {
            Some(s) if s.width >= area_w && s.height >= area_h => s,
            old => {
                // each way up to the next size a little over, to do this seldom
                let wide = old.as_ref().map_or(0, |s| s.width).max(area_w.next_multiple_of(128)).min(width);
                let high = old.as_ref().map_or(0, |s| s.height).max(area_h.next_multiple_of(128)).min(height);
                let sums = texture(device, "liquify sums", wide, high, LIQUIFY_SUMS_FORMAT);
                let next = texture(device, "liquify step", wide, high, pipes.format);
                LiquifyScratch {
                    width: wide,
                    height: high,
                    sums: sums.create_view(&wgpu::TextureViewDescriptor::default()),
                    next_view: next.create_view(&wgpu::TextureViewDescriptor::default()),
                    next,
                }
            }
        };
        let area = [x0 as f32, y0 as f32, area_w as f32, area_h as f32];
        let canvas = [canvas_w, canvas_h, across, down];
        let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
        let mut pass = render_pass(encoder, "liquify stamps", &scratch.sums, clear);
        pass.set_viewport(0.0, 0.0, area[2], area[3], 0.0, 1.0);
        pass.set_pipeline(&pipes.stamp);
        for st in stamps {
            let (mode, narrow) = st.mode.code();
            let offset = uniforms.push(&LiquifyUniform {
                stamp: [st.centre[0], st.centre[1], st.radius.max(LIQUIFY_LEAST_RADIUS), st.amount],
                way: [st.way[0], st.way[1], mode, narrow],
                canvas,
                area,
            });
            pass.set_bind_group(0, &self.uniform_bind, &[offset]);
            pass.draw(0..6, 0..1);
        }
        drop(pass);
        let reads = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("liquify step"),
            layout: &pipes.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&scratch.sums) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&field.view) },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(chosen.unwrap_or(&self.everything)),
                },
            ],
        });
        let offset = uniforms.push(&LiquifyUniform {
            stamp: [keep, 0.0, 0.0, 0.0],
            way: [0.0, 0.0, 0.0, if chosen.is_some() { 1.0 } else { 0.0 }],
            canvas,
            area,
        });
        let mut pass = render_pass(encoder, "liquify step", &scratch.next_view, clear);
        pass.set_viewport(0.0, 0.0, area[2], area[3], 0.0, 1.0);
        pass.set_pipeline(&pipes.step);
        pass.set_bind_group(0, &self.uniform_bind, &[offset]);
        pass.set_bind_group(1, &reads, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        encoder.copy_texture_to_texture(
            scratch.next.as_image_copy(),
            wgpu::TexelCopyTextureInfo {
                texture: &field.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: x0, y: y0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            extent(area_w, area_h),
        );
        field.scratch = Some(scratch);
    }

    /// `view` bound as an adjustment's source, with where it shows when `masked`: what is painted
    /// on, or else the selection.
    fn adjustment_bind(&self, device: &wgpu::Device, view: &wgpu::TextureView, masked: bool) -> wgpu::BindGroup {
        let painted = self.pencil.as_ref().map(|p| &p.view);
        let chosen =
            painted.or(self.selection.as_ref().map(|s| &s.view)).filter(|_| masked).unwrap_or(&self.everything);
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("adjustment pass"),
            layout: &self.pipelines.transform_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(chosen) },
            ],
        })
    }

    /// The edit's copy blurred by `sigma` canvas pixels, at a smaller size for wide blurs (halved
    /// until the blur is a few pixels wide where it runs); none when the blur is too small to do.
    fn blur_copy(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        sigma: f32,
    ) -> Option<wgpu::TextureView> {
        let device = &gpu.device;
        let t = self.transforming.as_ref()?;
        let (w, h) = (self.width, self.height);
        let mut scale = 1u32;
        while sigma / scale as f32 > 8.0 && scale < 32 && w / (scale * 2) > 0 && h / (scale * 2) > 0 {
            scale *= 2;
        }
        let small = |s: u32| (w.div_ceil(s).max(1), h.div_ceil(s).max(1));
        let mut pass = |encoder: &mut wgpu::CommandEncoder,
                        target: &wgpu::TextureView,
                        fs: &str,
                        source: &wgpu::BindGroup,
                        uniform: FilterUniform| {
            let Some(pipeline) = self.pipelines.filters.get(fs) else { return };
            let offset = uniforms.push(&uniform);
            let mut p = render_pass(encoder, "adjustment", target, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
            p.set_pipeline(pipeline);
            p.set_bind_group(0, source, &[]);
            p.set_bind_group(1, &self.uniform_bind, &[offset]);
            p.set_bind_group(2, &t.before_bind, &[]);
            p.draw(0..3, 0..1);
        };
        let mut current: Option<wgpu::TextureView> = None;
        let mut level = 1u32;
        while level < scale {
            level *= 2;
            let (lw, lh) = small(level);
            let next = self.blur_texture(device, "adjustment level", lw, lh, 0);
            let uniform =
                FilterUniform { a: [0.0; 4], b: [0.0; 4], size: [lw as f32, lh as f32, 0.0, 0.0], c: [0.0; 4] };
            let source = current.as_ref().map(|v| self.adjustment_bind(device, v, false));
            pass(encoder, &next, "fs_down", source.as_ref().unwrap_or(&t.bind), uniform);
            current = Some(next);
        }
        let s_sigma = sigma / scale as f32;
        if s_sigma < 0.3 {
            return current;
        }
        let (lw, lh) = small(scale);
        let reach = (s_sigma * 3.0).ceil().min(64.0);
        let size = [lw as f32, lh as f32, 0.0, 0.0];
        // the canvas's size: the first pass's into the scratch texture, read straight back (one
        // texture the canvas's size fewer to make: a tablet takes 15-25 ms for each)
        let across = if (lw, lh) == (w, h) {
            self.scratch.get(device).1.clone()
        } else {
            self.blur_texture(device, "adjustment across", lw, lh, 1)
        };
        let down = self.blur_texture(device, "adjustment down", lw, lh, 2);
        let source = current.as_ref().map(|v| self.adjustment_bind(device, v, false));
        pass(
            encoder,
            &across,
            "fs_blur",
            source.as_ref().unwrap_or(&t.bind),
            FilterUniform { a: [1.0, 0.0, s_sigma, reach], b: [0.0; 4], size, c: [0.0; 4] },
        );
        let source = self.adjustment_bind(device, &across, false);
        pass(
            encoder,
            &down,
            "fs_blur",
            &source,
            FilterUniform { a: [0.0, 1.0, s_sigma, reach], b: [0.0; 4], size, c: [0.0; 4] },
        );
        Some(down)
    }

    /// A blur's working texture `width` x `height` for `part` (0 a halving, 1 across, 2 down),
    /// made the first time and kept until the adjustment ends.
    fn blur_texture(&self, device: &wgpu::Device, label: &str, width: u32, height: u32, part: u8) -> wgpu::TextureView {
        let mut kept = self.blur_textures.lock().unwrap_or_else(PoisonError::into_inner);
        kept.entry((width, height, part))
            .or_insert_with(|| {
                texture(device, label, width, height, LAYER_FORMAT).create_view(&wgpu::TextureViewDescriptor::default())
            })
            .clone()
    }

    /// A new step: it joins the history and anything undone can no longer be redone.
    fn push_step(&mut self, mut step: Step) {
        // part of an edit held quietly: the step made as it is released holds it
        let held = self.held.as_ref().filter(|_| self.held_quietly).map(|h| h.layer);
        if let Some(layer) = held
            && step.doc.is_none()
            && step.selection.is_none()
            && step.flip.is_none()
            && step.pixels.iter().all(|s| s.layer == layer)
        {
            self.keep_spare_snapshot(step);
            return;
        }
        // what it changes keeping a store, other than with it, dries
        self.dry_changed(&mut step);
        self.steps_made += 1;
        step.made = self.steps_made;
        if step.name.is_none() {
            step.name = self.next_name.take();
        }
        for dropped in std::mem::take(&mut self.redo) {
            self.keep_spare_snapshot(dropped);
        }
        self.undo.push(step);
        // what it holds on the GPU and what it keeps compressed alike
        let held = |s: &Step| s.bytes() + s.packed_bytes();
        let mut bytes: u64 = self.undo.iter().map(held).sum();
        let most = self.history_most();
        while self.undo.len() > MAX_UNDO || (bytes > most && self.undo.len() > 1) {
            let dropped = self.undo.remove(0);
            bytes = bytes.saturating_sub(held(&dropped));
            self.keep_spare_snapshot(dropped);
        }
    }

    /// A step let go: its textures the canvas's size kept as spares.
    fn keep_spare_snapshot(&self, step: Step) {
        for s in step.pixels {
            if let Held::Texture(texture) = s.pixels {
                self.keep_spare(texture);
            }
        }
    }

    /// `texture` kept for reuse if it is the canvas's size and can be a layer, and fewer than
    /// [`SPARES_KEPT`] are kept.
    fn keep_spare(&self, texture: wgpu::Texture) {
        let layer_like = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST;
        let mut spares = self.spares.lock().unwrap_or_else(PoisonError::into_inner);
        if (texture.width(), texture.height()) == (self.width, self.height)
            && texture.format() == LAYER_FORMAT
            && texture.usage().contains(layer_like)
            && spares.len() < SPARES_KEPT
        {
            spares.push(texture);
        }
    }

    /// A kept texture the canvas's size, if there is one (its pixels whatever they were).
    fn take_spare(&self) -> Option<wgpu::Texture> {
        self.spares.lock().unwrap_or_else(PoisonError::into_inner).pop()
    }

    /// Composites the visible layers over the background inside `rect`, into `composite[0]`.
    /// Normal layers blend in place; other modes read what is below and write the other texture.
    fn composite(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
    ) {
        {
            let offset = uniforms.push(&self.background_uniform(doc));
            let mut pass = render_pass(encoder, "background", &self.composite_view, wgpu::LoadOp::Load);
            scissor(&mut pass, rect);
            pass.set_pipeline(&self.pipelines.solid);
            pass.set_bind_group(0, &self.stroke_bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }
        // the stack bottom up; a group's layers go onto its depth's pair of textures first, and
        // the group onto the stack where its entry is
        let main = Stack {
            first: (&self.composite, &self.composite_view),
            second: Second::OnDemand(&self.composite_second, device),
        };
        if let Some(c) = &self.caches {
            // what is below as it was, what is worked on, then what is above as it was
            encoder.copy_texture_to_texture(
                copy_at(&c.below.texture, rect.x0, rect.y0),
                copy_at(&self.composite, rect.x0, rect.y0),
                extent(rect.width(), rect.height()),
            );
            let mut current = 0;
            self.composite_items(device, doc, encoder, uniforms, rect, &c.live, true, &main, &mut current);
            if !c.above_items.is_empty() {
                let uniform = LayerUniform {
                    opacity: 1.0,
                    blend: BlendMode::Normal.id(),
                    tint: Look::PLAIN.tint,
                    ..Default::default()
                };
                let view = &c.above.view;
                self.draw_onto(
                    device,
                    encoder,
                    uniforms,
                    rect,
                    view,
                    None,
                    &self.stroke_view,
                    uniform,
                    BlendMode::Normal,
                    &main,
                    &mut current,
                );
            }
            main.settle(encoder, rect, current);
            return;
        }
        let current = self.composite_members(device, doc, encoder, uniforms, rect, None, &main);
        main.settle(encoder, rect, current);
    }

    /// The top level's items composited live while caches are used (from the one holding the
    /// current layer up to a run of plain items at the top: normal, the first not clipped to what
    /// is below the run), with every layer in them; none while something else is under way
    /// (Animation Assist's frames, an adjustment, liquify, a transform, a stroke elsewhere).
    fn live_items(&self, doc: &Document) -> Option<(Vec<LayerId>, std::ops::Range<usize>)> {
        if doc.animation.is_some() {
            return None;
        }
        let tops = doc.members(None);
        let mut top = doc.current();
        if doc.layer(top).is_some_and(|l| l.kind == LayerKind::Mask) {
            top = doc.layer(top)?.parent?;
        }
        for _ in 0..doc.layers().len() {
            match doc.group_of(top) {
                Some(g) => top = g,
                None => break,
            }
        }
        let mut start = tops.iter().position(|t| *t == top)?;
        // a layer clipped to another composites with it, in their clipping group
        if let Some(base) = doc.clip_base(top).filter(|_| doc.layer(top).is_some_and(|l| l.kind == LayerKind::Paint)) {
            start = tops.iter().position(|t| *t == base).unwrap_or(start);
        }
        let layer = |i: usize| tops.get(i).and_then(|t| doc.layer(*t));
        let mut end = tops.len();
        while end > start + 1 && tops.get(end - 1).is_some_and(|t| plain(doc, *t)) {
            end -= 1;
        }
        while end < tops.len() && layer(end).is_some_and(|l| l.clipped) {
            end += 1;
        }
        let live: HashSet<LayerId> = tops.get(start..end)?.iter().flat_map(|t| item_layers(doc, *t)).collect();
        // what is being worked on (a stroke, a smudge, a transform or adjustment, a held edit)
        // must be among them
        let worked = self
            .active
            .map(|a| a.layer)
            .into_iter()
            .chain(self.smudge.as_ref().map(|s| s.layer))
            .chain(self.transforming.iter().chain(&self.transform_more).map(|t| t.layer))
            .chain(self.held.as_ref().map(|h| h.layer))
            .chain(self.fill_preview.filter(|_| self.selection.is_some()).map(|f| f.layer));
        if worked.into_iter().any(|id| !live.contains(&id)) {
            return None;
        }
        Some((tops, start..end))
    }

    /// Makes (or keeps) the caches the composite is made around, while they are used: what is
    /// below the items worked on and what is above them, each remade only when what it was made
    /// from changed.
    fn ensure_caches(
        &mut self,
        gpu: &Gpu,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
    ) {
        let device = &gpu.device;
        let live = self.live_items(doc).filter(|_| self.cache_composites);
        // nothing below or above what is worked on: no picture of it would save any compositing
        let alone = live.as_ref().is_some_and(|(tops, live)| live.start == 0 && live.end >= tops.len());
        if alone {
            self.remake = None;
        }
        let Some((tops, live)) = live.filter(|_| !alone) else {
            // composited without them: their textures let go too, not kept for caches that may not
            // come back (a large canvas's four take hundreds of MB)
            self.caches = None;
            self.spare_caches = None;
            // everything shown composites: Animation Assist's frames around the current one, or
            // every layer
            let needed: Vec<LayerId> = match self.shown_frames(doc) {
                Some(shown) => shown.into_iter().collect(),
                None => doc.pixel_layer_ids().collect(),
            };
            self.restore_all(gpu, needed, false);
            return;
        };
        let below_items = tops.get(..live.start).unwrap_or_default().to_vec();
        let above_items = tops.get(live.end..).unwrap_or_default().to_vec();
        let below_key = items_key(doc, &below_items, true);
        let above_key = items_key(doc, &above_items, false);
        // a remake of these same caches goes on; of others, starts again
        let same = |r: &Remake| {
            r.below_items == below_items
                && r.below_key == below_key
                && r.above_items == above_items
                && r.above_key == above_key
        };
        if self.remake.as_ref().is_some_and(same) {
            self.send_now(gpu, encoder, uniforms);
            self.go_on_remaking(gpu, doc);
            return;
        }
        // or made in the textures of those let go or of a remake left off: what they hold is
        // made again
        let stale = self.remake.take().map(|r| r.caches).or_else(|| self.spare_caches.take()).map(|mut c| {
            c.below_items.clear();
            c.below_key = !below_key;
            c.above_items.clear();
            c.above_key = !above_key;
            c
        });
        let mut caches = self.caches.take().or(stale).unwrap_or_else(|| {
            // (on a device of little memory, with no second textures of their own)
            let paired = !self.low_memory();
            let (width, height) = (self.width, self.height);
            Caches {
                live: Vec::new(),
                live_layers: HashSet::new(),
                below: CachePicture::new(device, "below", width, height, paired),
                below_items: Vec::new(),
                // nothing matches until made
                below_key: !below_key,
                above: CachePicture::new(device, "above", width, height, paired),
                above_items: Vec::new(),
                above_key: !above_key,
            }
        });
        let full = self.full();
        let remake_below = caches.below_items != below_items || caches.below_key != below_key;
        let remake_above = caches.above_items != above_items || caches.above_key != above_key;
        // what is composited needs its layers: the items worked on (and what the first is clipped
        // to), and what is cached when it is made again
        let mut needed: Vec<LayerId> =
            tops.get(live.clone()).unwrap_or_default().iter().flat_map(|t| item_layers(doc, *t)).collect();
        needed.extend(tops.get(live.start).into_iter().flat_map(|first| clip_base_and_mask(doc, *first)));
        if remake_below {
            needed.extend(below_items.iter().flat_map(|t| item_layers(doc, *t)));
        }
        if remake_above {
            needed.extend(above_items.iter().flat_map(|t| item_layers(doc, *t)));
        }
        let most = self.most_resident();
        let missing = needed.iter().filter(|id| !self.layers.contains_key(*id)).count();
        if self.layers.len().saturating_add(missing) > most {
            // more than fit: remade a part at a time, a little each render, each part's layers let
            // go before the next comes back; the composite waits for it
            let mut keep: HashSet<LayerId> =
                tops.get(live.clone()).unwrap_or_default().iter().flat_map(|t| item_layers(doc, *t)).collect();
            keep.extend(tops.get(live.start).into_iter().flat_map(|first| clip_base_and_mask(doc, *first)));
            keep.extend(self.active.map(|a| a.layer));
            keep.extend(self.held.as_ref().map(|h| h.layer));
            self.restore_all(gpu, keep.iter().copied().collect::<Vec<_>>(), false);
            // the work so far first, so what is cached is made from it
            self.send_now(gpu, encoder, uniforms);
            let mut start = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("remake") });
            let mut start_uniforms = UniformData::default();
            if remake_below {
                let offset = start_uniforms.push(&self.background_uniform(doc));
                let mut pass =
                    render_pass(&mut start, "below", &caches.below.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
                pass.set_pipeline(&self.pipelines.solid);
                pass.set_bind_group(0, &self.stroke_bind, &[]);
                pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                pass.draw(0..3, 0..1);
            }
            if remake_above {
                drop(render_pass(
                    &mut start,
                    "above",
                    &caches.above.view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                ));
            }
            self.write_uniforms(gpu, &start_uniforms);
            gpu.queue.submit([start.finish()]);
            caches.live = tops.get(live).unwrap_or_default().to_vec();
            caches.live_layers = caches.live.iter().flat_map(|t| item_layers(doc, *t)).collect();
            self.remake = Some(Remake {
                caches,
                below: remake_below.then_some((0, 0)),
                above: remake_above.then_some((0, 0)),
                below_items,
                below_key,
                above_items,
                above_key,
                keep,
                started: std::time::Instant::now(),
                slices: 0,
                largest_part: 0,
                restored: 0,
                restoring: std::time::Duration::ZERO,
            });
            self.go_on_remaking(gpu, doc);
            return;
        }
        self.restore_all(gpu, needed, false);
        if remake_below {
            let offset = uniforms.push(&self.background_uniform(doc));
            {
                let mut pass =
                    render_pass(encoder, "below", &caches.below.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
                pass.set_pipeline(&self.pipelines.solid);
                pass.set_bind_group(0, &self.stroke_bind, &[]);
                pass.set_bind_group(1, &self.uniform_bind, &[offset]);
                pass.draw(0..3, 0..1);
            }
            let stack = caches.below.stack(&self.composite_second, device);
            let mut current = 0;
            self.composite_items(device, doc, encoder, uniforms, full, &below_items, true, &stack, &mut current);
            stack.settle(encoder, full, current);
            caches.below_items = below_items;
            caches.below_key = below_key;
        }
        if remake_above {
            drop(render_pass(encoder, "above", &caches.above.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)));
            let stack = caches.above.stack(&self.composite_second, device);
            let mut current = 0;
            self.composite_items(device, doc, encoder, uniforms, full, &above_items, true, &stack, &mut current);
            stack.settle(encoder, full, current);
            caches.above_items = above_items;
            caches.above_key = above_key;
        }
        caches.live = tops.get(live).unwrap_or_default().to_vec();
        caches.live_layers = caches.live.iter().flat_map(|t| item_layers(doc, *t)).collect();
        self.caches = Some(caches);
    }

    /// With Animation Assist on (and nothing else under way), the layers of the frames shown: the
    /// current (or played) one, its onion skins, and a background or foreground frame.
    fn shown_frames(&self, doc: &Document) -> Option<HashSet<LayerId>> {
        let a = doc.animation.as_ref()?;
        let busy =
            self.transforming.is_some() || self.liquify.is_some() || self.pencil.is_some() || self.held.is_some();
        if busy || self.smudge.is_some() {
            return None;
        }
        let frames = animation::frames(doc);
        let focus = self.play_frame.or_else(|| animation::current_frame(doc))?;
        let shown: HashSet<LayerId> = frames
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !matches!(animation::look(a, *i, frames.len(), focus, self.play_frame.is_some()), FrameLook::Hidden)
            })
            .flat_map(|(_, f)| item_layers(doc, *f))
            .collect();
        Some(shown)
    }

    /// How many layers' textures fit the budget (any number without one).
    pub fn most_resident(&self) -> usize {
        if self.resident_budget == 0 {
            return usize::MAX;
        }
        // the history takes from the same memory, a layer's worth at a time
        let per = (u64::from(self.width) * u64::from(self.height) * 4).max(1);
        let room = self.resident_budget.saturating_sub(self.history_bytes() / per * per);
        most_resident(room.max(1), self.width, self.height)
    }

    /// Lets go of the textures of layers unchanged since parked (their compressed copies kept),
    /// but those in `keep`, as far as the next part of a remake wants room.
    fn let_go_clean(&mut self, keep: &HashSet<LayerId>) {
        // only as many as the next part wants room for, needed least lately first: layers that
        // fit stay (letting many textures go at once holds a frame up)
        let most = self.most_resident();
        let wanted = most.saturating_sub(LET_GO_ROOM);
        if self.layers.len() <= wanted {
            return;
        }
        let mut clean: Vec<LayerId> =
            self.layers.keys().filter(|id| !keep.contains(*id) && self.parked.contains_key(*id)).copied().collect();
        clean.sort_by_key(|id| self.needed_at.get(id).copied().unwrap_or(0));
        for id in clean {
            if self.layers.len() <= wanted {
                break;
            }
            self.layers.remove(&id);
        }
    }

    /// Puts `uniforms` in the uniform buffer for the work about to be sent; one that would not fit
    /// (the buffer sized for less) is said in the log, as the device refuses it.
    fn write_uniforms(&self, gpu: &Gpu, uniforms: &UniformData) {
        if uniforms.data.is_empty() {
            return;
        }
        if uniforms.data.len() as u64 > self.uniform_slots * SLOT {
            log::error!("uniforms outgrew their buffer ({} bytes, {} slots)", uniforms.data.len(), self.uniform_slots);
        }
        gpu.queue.write_buffer(&self.uniform_buffer, 0, &uniforms.data);
    }

    /// Sends the work recorded so far (with its uniforms), going on with a new encoder: what it
    /// was sent as.
    fn send_now(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
    ) -> wgpu::SubmissionIndex {
        let fresh = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("canvas") });
        let done = std::mem::replace(encoder, fresh);
        self.write_uniforms(gpu, uniforms);
        let sent = gpu.queue.submit([done.finish()]);
        *uniforms = UniformData::default();
        sent
    }

    /// Lays `instances` (the frame's stamps from `first` on, uploaded already) into `target` by
    /// their stroke's `rule` pixel by pixel (see [`by_rule`]): a part of the canvas at most
    /// [`RULE_PART`] pixels a side at a time (smaller where its list of tiles would hold more than
    /// a list may: see [`rule_lists`]), each pixel going through the stamps over its tile in order
    /// as its own paint stands after each, then the part copied into the stroke. A part whose list
    /// couldn't be made (past the GPU's memory) is left out, and that said once.
    fn lay_by_rule(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        (uniform, brush): (u32, &wgpu::BindGroup),
        instances: &[StampInstance],
        first: u32,
        (texture, target): (&wgpu::Texture, &wgpu::TextureView),
        rule: u32,
    ) {
        let Some(out) = self.rule_out.clone() else { return };
        let pipelines = Arc::clone(&self.pipelines);
        let Some(compute) = pipelines.compute.as_ref() else { return };
        let limits = gpu.device.limits();
        let room = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size) / 4;
        let most = self.rule_list_most.min(usize::try_from(room).unwrap_or(usize::MAX));
        let binds = RuleBinds {
            uniforms: self.uniform_buffer.clone(),
            stamps: self.stamp_buffer.clone(),
            target: target.clone(),
            out: out.clone(),
        };
        let bounds = instances.iter().fold(IRect::EMPTY, |b, s| b.union(quad_reach(s))).intersect(self.full());
        let part = RULE_PART as i32;
        let mut y0 = bounds.y0;
        while y0 < bounds.y1 {
            let mut x0 = bounds.x0;
            while x0 < bounds.x1 {
                let whole = IRect { x0, y0, x1: (x0 + part).min(bounds.x1), y1: (y0 + part).min(bounds.y1) };
                x0 += part;
                for (rect, words) in rule_lists(instances, first, whole, rule, most) {
                    let Some(bind) = self.rule_list(gpu, &words, &binds, &compute.rule_layout) else { continue };
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("stamp rule"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&compute.stamp_rule);
                    pass.set_bind_group(0, &bind, &[uniform]);
                    pass.set_bind_group(1, brush, &[]);
                    pass.dispatch_workgroups(rect.width().div_ceil(RULE_TILE), rect.height().div_ceil(RULE_TILE), 1);
                    drop(pass);
                    self.dispatched.fetch_add(1, Ordering::Relaxed);
                    gpu.copy_buffer_to_texture(
                        encoder,
                        wgpu::TexelCopyBufferInfo {
                            buffer: &out,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(RULE_PART * 8),
                                rows_per_image: Some(rect.height()),
                            },
                        },
                        copy_at(texture, rect.x0, rect.y0),
                        extent(rect.width(), rect.height()),
                    );
                }
            }
            y0 += part;
        }
    }

    /// The bind group for the next part of this render's rule passes (see [`RuleLists`]), its list
    /// holding `words` (written through the queue, ahead of the work it is read by): a kept list,
    /// grown if it is too small, bound with `binds`. None if it couldn't be made, said once.
    fn rule_list(
        &mut self,
        gpu: &Gpu,
        words: &[u32],
        binds: &RuleBinds,
        layout: &wgpu::BindGroupLayout,
    ) -> Option<wgpu::BindGroup> {
        let device = &gpu.device;
        let bytes = (words.len() as u64 * 4).max(4);
        let at = self.rule_lists.next;
        self.rule_lists.largest = self.rule_lists.largest.max(words.len());
        let roomy = self.rule_lists.kept.get(at).is_some_and(|l| l.buffer.size() >= bytes);
        if !roomy {
            // in steps, so that a list a little longer than the last doesn't make one each frame
            let room = device.limits().max_storage_buffer_binding_size;
            let most = u64::try_from(self.rule_list_most).unwrap_or(u64::MAX).saturating_mul(4).min(room);
            let size = bytes.next_power_of_two().max(RULE_LIST_LEAST).min(most).max(bytes);
            let buffer = self.made_or_told(device, |device| rule_list_buffer(device, size))?;
            let list = RuleList { buffer, bind: None };
            match self.rule_lists.kept.get_mut(at) {
                Some(kept) => *kept = list,
                None => self.rule_lists.kept.push(list),
            }
        }
        self.rule_lists.next += 1;
        let list = self.rule_lists.kept.get_mut(at)?;
        gpu.queue.write_buffer(&list.buffer, 0, bytemuck::cast_slice(words));
        if let Some((bound, bind)) = &list.bind
            && bound == binds
        {
            return Some(bind.clone());
        }
        let room = device.limits().max_storage_buffer_binding_size;
        let stamps = NonZeroU64::new(binds.stamps.size().min(room) / 4 * 4);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stamp rule"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &binds.uniforms,
                        offset: 0,
                        size: NonZeroU64::new(UNIFORM_SIZE),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &binds.stamps,
                        offset: 0,
                        size: stamps,
                    }),
                },
                wgpu::BindGroupEntry { binding: 2, resource: list.buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&binds.target) },
                wgpu::BindGroupEntry { binding: 4, resource: binds.out.as_entire_binding() },
            ],
        });
        list.bind = Some((binds.clone(), bind.clone()));
        Some(bind)
    }

    /// What `make` makes, unless the device refuses it (past its memory, or lost): then none, the
    /// work that wanted it left out, and the first such said in the log.
    fn made_or_told<T>(&mut self, device: &wgpu::Device, make: impl FnOnce(&wgpu::Device) -> T) -> Option<T> {
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let made = make(device);
        let failed = pollster::block_on(invalid.pop()).or(pollster::block_on(memory.pop()));
        let Some(e) = failed else { return Some(made) };
        if !std::mem::replace(&mut self.rule_lists.told, true) {
            log::error!("stamps laid by their rule are left out: {e}");
        }
        self.work_left_out = true;
        None
    }

    /// Whether work has been left out since this was last asked, for want of what it takes on the
    /// GPU (see [`Canvas::lay_by_rule`]): what was drawn then isn't all of it.
    pub fn take_work_left_out(&mut self) -> bool {
        std::mem::take(&mut self.work_left_out)
    }

    /// The most words a list of the rule's tiles is to hold here, in place of [`RULE_LIST_MOST`]
    /// (parts of the canvas that would take more laid in smaller ones): for tests.
    #[doc(hidden)]
    pub fn set_rule_list_most(&mut self, words: usize) {
        self.rule_list_most = words.max(8);
    }

    /// The most words a list of the rule's tiles has held: for tests.
    #[doc(hidden)]
    pub fn largest_rule_list(&self) -> usize {
        self.rule_lists.largest
    }

    /// Sends the work recorded so far with the three kinds of uniforms a render's painting uses,
    /// going on with a new encoder (see [`WORK_AT_ONCE`]).
    fn send_piece(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        (uniforms, smudge, wet): (&mut UniformData, &mut UniformData, &mut UniformData),
    ) {
        if !smudge.data.is_empty() {
            gpu.queue.write_buffer(&self.smudge_params, 0, &smudge.data);
        }
        if !wet.data.is_empty() {
            gpu.queue.write_buffer(&self.wet_params, 0, &wet.data);
        }
        let at = std::time::Instant::now();
        let sent = self.send_now(gpu, encoder, uniforms);
        *smudge = UniformData::default();
        *wet = UniformData::default();
        self.pieces_sent = self.pieces_sent.wrapping_add(1);
        self.wait_if_paced(gpu, sent, at, false);
    }

    /// Goes on remaking the caches for a while (parts of whole items, each part's layers brought
    /// back, composited, sent, then let go before the next part's come back); once both are done,
    /// they are the caches and the whole composite is made again.
    fn go_on_remaking(&mut self, gpu: &Gpu, doc: &Document) {
        let Some(mut r) = self.remake.take() else { return };
        let device = &gpu.device;
        let full = self.full();
        let deadline = std::time::Instant::now() + REMAKE_SLICE;
        let (mut restored, mut restoring, mut largest) = (0, std::time::Duration::ZERO, 0);
        loop {
            let (below, items, progress) = match (r.below, r.above) {
                (Some(p), _) => (true, &r.below_items, p),
                (None, Some(p)) => (false, &r.above_items, p),
                (None, None) => break,
            };
            let (mut at, mut current) = progress;
            // as many whole items as fit and the slice's time allows (at least one), a layer with
            // those clipped to it (their clipping group) as one, each with what it is clipped to; an
            // item painted nowhere is passed over, a normal one composites only where it is painted
            let room = self.most_resident().saturating_sub(self.layers.len()).max(1);
            let mut part = Vec::new();
            let mut layers = Vec::new();
            let mut staged = 0;
            while let Some(&item) = items.get(at) {
                let n = 1 + clipped_run(doc, items.get(at + 1..).unwrap_or_default(), item).len();
                let unit = at..at + n;
                let mut more: Vec<LayerId> =
                    items.get(unit.clone()).unwrap_or_default().iter().flat_map(|t| item_layers(doc, *t)).collect();
                more.extend(clip_base_and_mask(doc, item));
                // the time counts bringing layers back, not the compositing after: the count
                // keeps a part whose layers come back quickly from compositing too long
                let late = std::time::Instant::now() >= deadline;
                let full_part = part.len() >= MOST_PART_ITEMS || layers.len() + more.len() > room;
                if !part.is_empty() && (late || full_part) {
                    break;
                }
                at += n;
                let painted = self.painted(&more).intersect(full);
                if painted.is_empty() {
                    continue;
                }
                // a normal item draws in place; another mode writes the stack's other texture, which
                // has to be whole
                let normal = doc.layer(item).is_some_and(|l| l.blend == BlendMode::Normal);
                let rect = if normal { painted } else { full };
                // brought back now (the slow part, so the time taken counts), the staged pixels sent
                // on now and then so they don't pile up
                staged += more.len();
                let restore_started = std::time::Instant::now();
                self.restore_all(gpu, more.iter().copied(), false);
                restoring += restore_started.elapsed();
                restored += more.len();
                if staged >= 8 {
                    gpu.queue.submit(std::iter::empty());
                    staged = 0;
                }
                layers.extend(more);
                part.push((unit, rect));
            }
            largest = largest.max(part.len());
            let picture = if below { &r.caches.below } else { &r.caches.above };
            let stack = picture.stack(&self.composite_second, device);
            let mut encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("cache part") });
            let mut uniforms = UniformData::default();
            for (unit, rect) in &part {
                self.composite_items(
                    device,
                    doc,
                    &mut encoder,
                    &mut uniforms,
                    *rect,
                    items.get(unit.clone()).unwrap_or_default(),
                    true,
                    &stack,
                    &mut current,
                );
            }
            let done = at >= items.len();
            // a second texture borrowed from the composite is given back between parts
            if done || picture.borrows() {
                stack.settle(&mut encoder, full, current);
                current = 0;
            }
            self.write_uniforms(gpu, &uniforms);
            gpu.queue.submit([encoder.finish()]);
            self.let_go_clean(&r.keep);
            gpu.flush();
            let next = (!done).then_some((at, current));
            if below {
                r.below = next;
            } else {
                r.above = next;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
        }
        r.slices += 1;
        r.restored += restored;
        r.restoring += restoring;
        r.largest_part = r.largest_part.max(largest);
        if r.below.is_some() || r.above.is_some() {
            self.remake = Some(r);
            return;
        }
        log::info!(
            "caches remade in {} ms over {} renders: {} items (at most {} a part), {} layers brought back in {} ms",
            r.started.elapsed().as_millis(),
            r.slices,
            r.below_items.len() + r.above_items.len(),
            r.largest_part,
            r.restored,
            r.restoring.as_millis()
        );
        self.last_remake = Some(RemakeStats { renders: r.slices, largest_part: r.largest_part });
        // made: they are the caches, and the whole picture is composited again around them
        let Remake { mut caches, below_items, below_key, above_items, above_key, .. } = r;
        caches.below_items = below_items;
        caches.below_key = below_key;
        caches.above_items = above_items;
        caches.above_key = above_key;
        self.caches = Some(caches);
        self.dirty = self.full();
    }

    /// Whether another layer's texture fits the budget.
    pub fn has_room(&self) -> bool {
        self.layers.len() < self.most_resident()
    }

    /// Keeps layer `id`'s pixels (premultiplied RGBA, the canvas's size) compressed, without a
    /// texture, as a layer parked: for an artwork opening with more layers than fit.
    pub fn park_pixels(&mut self, id: LayerId, rgba: &[u8]) -> Result<(), GpuError> {
        let expected = self.width as usize * self.height as usize * 4;
        if rgba.len() != expected {
            return Err(GpuError::Readback(format!("layer {id:?}: {} bytes, expected {expected}", rgba.len())));
        }
        self.park_ready(id, ReadyToPark::of(rgba, self.width, self.height));
        Ok(())
    }

    /// As [`Canvas::upload_layer`], keeping `ready` (made from the same pixels by
    /// [`ReadyToPark::of`]) as the layer's compressed copy: letting its texture go later, while
    /// it is unchanged, costs nothing.
    pub fn upload_layer_kept(
        &mut self,
        gpu: &Gpu,
        id: LayerId,
        rgba: &[u8],
        ready: ReadyToPark,
        painted: Option<IRect>,
    ) -> Result<(), GpuError> {
        self.upload_layer_painted(gpu, id, rgba, painted)?;
        self.parked.insert(id, ready.parked);
        self.pictures.insert(id, ready.pictures);
        Ok(())
    }

    /// Parks layer `id` with pixels already made ready (by [`ReadyToPark::of`], with this
    /// canvas's size).
    pub fn park_ready(&mut self, id: LayerId, ready: ReadyToPark) {
        self.layers.remove(&id);
        self.parked.insert(id, ready.parked);
        self.pictures.insert(id, ready.pictures);
        // new pixels, as an upload's: saved next (a canvas made from its files forgets this)
        self.touched(id);
        self.invalidate();
    }

    /// The most uniform slots `op` takes in a render (among `ops`, the render's work): a liquify
    /// drag's stamps one each, a transform one for each layer it moves (those the same render adds
    /// too), a filter one for each halving of a wide blur and its passes; the rest one or none.
    fn slots_for(&self, op: &Op, ops: &[Op]) -> usize {
        match op {
            Op::LiquifyStamps(stamps) => stamps.len() + 1,
            Op::TransformSet { .. } | Op::TransformMesh { .. } => {
                let added = ops.iter().filter(|o| matches!(o, Op::TransformAlso(_))).count();
                1 + self.transform_more.len() + added
            }
            Op::FilterSet(_) | Op::PluginFilter(_) => FILTER_SLOTS,
            _ => 2,
        }
    }

    /// Whether work keeps the caches: it changes only the pixels of layers worked on (painting,
    /// transforms and adjustments, held edits, clearing, and undoing or redoing those).
    fn keeps_caches(&self, op: &Op, live: &HashSet<LayerId>) -> bool {
        let only_live = |step: Option<&Step>| {
            step.is_some_and(|s| {
                s.doc.is_none() && s.flip.is_none() && s.pixels.iter().all(|p| live.contains(&p.layer))
            })
        };
        let transformed_live = || self.transforming.iter().chain(&self.transform_more).all(|t| live.contains(&t.layer));
        match op {
            Op::Stamps { layer, .. } => live.contains(layer),
            Op::Commit(stroke) => live.contains(&stroke.layer),
            Op::Cancel
            | Op::SaveTip(_)
            | Op::Untip(_)
            | Op::RewindInPlace(_)
            | Op::SecondReached(_)
            | Op::Mark
            | Op::Name(_)
            | Op::OutsideChange(_)
            | Op::Collapse
            | Op::Within(_) => true,
            Op::Undo => only_live(self.undo.last()),
            Op::Redo => only_live(self.redo.last()),
            Op::TransformBegin(id)
            | Op::TransformAlso(id)
            | Op::Hold(id)
            | Op::Put(id, _)
            | Op::PutRegion { layer: id, .. }
            | Op::Clear(id, _)
            | Op::Invert(id, _)
            | Op::Fill(id, _)
            | Op::Wipe(id) => live.contains(id),
            Op::TransformSet { .. }
            | Op::TransformMesh { .. }
            | Op::FilterSet(_)
            | Op::PluginFilter(_)
            | Op::LiquifyBegin
            | Op::PencilBegin
            | Op::LiquifyStamps(_)
            | Op::LiquifyScale(_)
            | Op::LiquifyClear
            | Op::LiquifyMark
            | Op::LiquifyTakeBack
            | Op::LiquifyUndo
            | Op::LiquifyRedo
            | Op::LiquifyKeep
            | Op::LiquifyResume
            | Op::LiquifyForget
            | Op::TransformEnd { .. } => transformed_live(),
            Op::Release { before: None, .. } => self.held.as_ref().is_none_or(|h| live.contains(&h.layer)),
            Op::Write { layers, before: None } => layers.iter().all(|(id, ..)| live.contains(id)),
            _ => false,
        }
    }

    /// The members of `group` (None: the top level) bottom up onto `stack`; returns which of its
    /// textures holds the result.
    #[allow(clippy::too_many_arguments)]
    fn composite_members(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        group: Option<LayerId>,
        stack: &Stack<'_>,
    ) -> usize {
        let mut current = 0usize;
        self.composite_items(
            device,
            doc,
            encoder,
            uniforms,
            rect,
            &doc.members(group),
            group.is_none(),
            stack,
            &mut current,
        );
        current
    }

    /// `items` (a level's members, bottom up; `top` the top level's) onto `stack`, whose result
    /// is in the stack's first texture (`current` 0) or its second (1).
    #[allow(clippy::too_many_arguments)]
    fn composite_items(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        items: &[LayerId],
        top: bool,
        stack: &Stack<'_>,
        current: &mut usize,
    ) {
        // Animation Assist: the top level's frames show around the current (or played) one; none
        // for a frame not shown
        let animation = if top { doc.animation.as_ref() } else { None };
        let frames = animation.map(|_| animation::frames(doc)).unwrap_or_default();
        let focus = animation.and_then(|_| self.play_frame.or_else(|| animation::current_frame(doc)));
        let look_of = |id: LayerId| match (animation, focus, frames.iter().position(|f| *f == id)) {
            (Some(a), Some(c), Some(i)) => match animation::look(a, i, frames.len(), c, self.play_frame.is_some()) {
                FrameLook::Shown => Some(Look::PLAIN),
                FrameLook::Onion { color, opacity } => {
                    Some(Look { tint: [color[0], color[1], color[2], 1.0], opacity })
                }
                FrameLook::Hidden => None,
            },
            _ => Some(Look::PLAIN),
        };
        let mut at = 0;
        while let Some(&id) = items.get(at) {
            at += 1;
            let Some(layer) = doc.layer(id) else { continue };
            // another layer shown alone
            if doc.soloed_out(id) {
                continue;
            }
            let Some(look) = look_of(id) else { continue };
            match layer.kind {
                LayerKind::Mask => {}
                LayerKind::Paint => {
                    // with the layers clipped to it just above, a clipping group (a layer clipped
                    // to one not shown goes through that one's alpha on its own)
                    let clipped = clipped_run(doc, items.get(at..).unwrap_or_default(), id);
                    if clipped.is_empty() {
                        self.composite_layer(
                            device, doc, encoder, uniforms, rect, layer, look, CLIP_NONE, stack, current,
                        );
                    } else {
                        at += clipped.len();
                        let group = ClipGroup { base: layer, look, clipped, looks: &look_of };
                        self.composite_clip_group(device, doc, encoder, uniforms, rect, group, stack, current);
                    }
                }
                LayerKind::Group => {
                    if !layer.visible || layer.opacity <= 0.0 {
                        continue;
                    }
                    // its members straight onto what is below (an onion skin's frame on its own,
                    // to be tinted whole)
                    if layer.passes_through() && look.tint[3] == 0.0 {
                        let members = doc.members(Some(id));
                        self.composite_items(device, doc, encoder, uniforms, rect, &members, false, stack, current);
                        continue;
                    }
                    let Some(view) = self.composite_group(device, doc, encoder, uniforms, rect, id) else { continue };
                    let uniform = LayerUniform {
                        opacity: layer.opacity.clamp(0.0, 1.0) * look.opacity,
                        blend: layer.blend.id(),
                        tint: look.tint,
                        ..Default::default()
                    };
                    self.draw_onto(
                        device,
                        encoder,
                        uniforms,
                        rect,
                        view,
                        None,
                        &self.stroke_view,
                        uniform,
                        layer.blend,
                        stack,
                        current,
                    );
                }
            }
        }
    }

    /// Group `id`'s members composited over transparency on the textures for its depth; returns
    /// the view holding the result.
    fn composite_group(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        id: LayerId,
    ) -> Option<&wgpu::TextureView> {
        let (textures, views) = self.groups.get(doc.depth(id))?;
        let inner = Stack::pair(textures, views);
        drop(render_pass(encoder, "group clear", &views[0], wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)));
        let at = self.composite_members(device, doc, encoder, uniforms, rect, Some(id), &inner);
        inner.settle(encoder, rect, at);
        Some(&views[0])
    }

    /// A clipping group onto a stack: its base (as its look shows it) and the layers clipped to it
    /// composited on their own, each of those blended onto the base by its mode as if the base
    /// were opaque and shown as much as the base is (as alpha lock paints: no colour of the base
    /// shows at its soft edges), then the group onto the stack by the base's mode and opacity.
    #[allow(clippy::too_many_arguments)]
    fn composite_clip_group(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        group: ClipGroup<'_>,
        stack: &Stack<'_>,
        current: &mut usize,
    ) {
        let ClipGroup { base, look, clipped, looks } = group;
        // a hidden base hides what is clipped to it
        let opacity = base.opacity.clamp(0.0, 1.0) * look.opacity;
        if !base.visible || opacity <= 0.0 || !self.layers.contains_key(&base.id) {
            return;
        }
        let (texture, view) = self.clip_group.get(device);
        let inner = Stack { first: (texture, view), second: Second::OnDemand(&self.clip_group_second, device) };
        let mut at = 0;
        // the base at full, with the stroke being drawn on it (or its mask), written over what was
        // there
        self.composite_layer(device, doc, encoder, uniforms, rect, base, Look::PLAIN, CLIP_BASE, &inner, &mut at);
        for &id in clipped {
            let Some(layer) = doc.layer(id) else { continue };
            if doc.soloed_out(id) {
                continue;
            }
            let Some(look) = looks(id) else { continue };
            self.composite_layer(device, doc, encoder, uniforms, rect, layer, look, CLIP_ATOP, &inner, &mut at);
        }
        let view = if at == 0 { view } else { inner.second().1 };
        let uniform = LayerUniform { opacity, blend: base.blend.id(), tint: look.tint, ..Default::default() };
        self.draw_onto(
            device,
            encoder,
            uniforms,
            rect,
            view,
            None,
            &self.stroke_view,
            uniform,
            base.blend,
            stack,
            current,
        );
    }

    /// One paint layer (through its mask, with the stroke being drawn on it or its mask) onto a
    /// stack whose result is in its first texture (`current` 0) or its second (1). `role`: in a
    /// clipping group, its base (CLIP_BASE: at full, the group taking its opacity and mode) or a
    /// layer clipped to it (CLIP_ATOP); else CLIP_NONE, and then a layer clipped to a base not
    /// shown goes through that base's alpha.
    #[allow(clippy::too_many_arguments)]
    fn composite_layer(
        &self,
        device: &wgpu::Device,
        doc: &Document,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        layer: &Layer,
        look: Look,
        role: u32,
        stack: &Stack<'_>,
        current: &mut usize,
    ) {
        let clip = doc.clip_base(layer.id).filter(|_| role == CLIP_NONE);
        let clip_visible = clip.is_none_or(|id| doc.layer(id).is_some_and(|l| l.visible));
        let (opacity, blend) =
            if role == CLIP_BASE { (1.0, BlendMode::Normal) } else { (layer.opacity.clamp(0.0, 1.0), layer.blend) };
        if !layer.visible || !clip_visible || opacity <= 0.0 {
            return;
        }
        let Some(gpu_layer) = self.layers.get(&layer.id) else { return };
        let clip_view = clip.and_then(|id| self.layers.get(&id)).map_or(&self.stroke_view, |c| &c.view);
        // clipping follows the base as its mask shows it
        let clip_mask_view = clip
            .and_then(|b| doc.mask_of(b))
            .filter(|m| doc.layer(*m).is_some_and(|l| l.visible))
            .and_then(|m| self.layers.get(&m))
            .map(|m| &m.view);
        let mask = doc.mask_of(layer.id).filter(|m| doc.layer(*m).is_some_and(|l| l.visible));
        let mask_view = mask.and_then(|m| self.layers.get(&m)).map(|m| &m.view);
        // the stroke being drawn shows on its layer, or through the mask it is painting
        let stroke = self.active.filter(|s| (s.layer == layer.id || Some(s.layer) == mask) && !s.pencil);
        // else a fill shown over what is selected, on the layer or its mask
        let fill = self
            .fill_preview
            .filter(|f| stroke.is_none() && self.selection.is_some() && (f.layer == layer.id || Some(f.layer) == mask));
        let uniform = LayerUniform {
            opacity: opacity * look.opacity,
            tint: look.tint,
            stroke_mode: match stroke.map(|s| s.style.tool) {
                None => STROKE_NONE,
                // the stroke changes the layer itself
                _ if stroke.is_some_and(|s| s.style.in_place()) => STROKE_NONE,
                Some(StrokeTool::Paint) if stroke.is_some_and(|s| s.style.preserve_alpha) => STROKE_PAINT_LOCKED,
                Some(StrokeTool::Paint) => STROKE_PAINT,
                Some(StrokeTool::Erase) => STROKE_ERASE,
                Some(StrokeTool::Laid) => self.laid_mode(),
                // the smudge changes the layer itself
                Some(StrokeTool::Smudge) => STROKE_NONE,
            },
            stroke_opacity: stroke.map_or(0.0, |s| s.style.opacity.clamp(0.0, 1.0)),
            blend: blend.id(),
            clipped: if clip.is_some() { CLIP_BY_BASE } else { role },
            clip_masked: if clip_mask_view.is_some() { 1.0 } else { 0.0 },
            masked: if mask_view.is_some() { 1.0 } else { 0.0 },
            stroke_on_mask: if stroke.is_some_and(|s| Some(s.layer) == mask) { 1.0 } else { 0.0 },
            ..Default::default()
        }
        .with_grain(stroke.as_ref().map(|s| &s.style))
        .with_paper(stroke.is_some(), self.paper_look())
        .with_dual(stroke.as_ref())
        .with_fill(fill, mask);
        let mask_view = mask_view.unwrap_or(&self.stroke_view);
        self.draw_onto(
            device,
            encoder,
            uniforms,
            rect,
            &gpu_layer.view,
            Some((clip_view, clip_mask_view.unwrap_or(&self.stroke_view))),
            mask_view,
            uniform,
            blend,
            stack,
            current,
        );
    }

    /// `view` (a layer or a group's result) drawn onto a stack: "over" for normal (atop for a
    /// layer in a clipping group, written as it is for the group's base), else blended with what
    /// is below into the stack's other texture.
    #[allow(clippy::too_many_arguments)]
    fn draw_onto(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        rect: IRect,
        view: &wgpu::TextureView,
        clip: Option<(&wgpu::TextureView, &wgpu::TextureView)>,
        mask: &wgpu::TextureView,
        uniform: LayerUniform,
        blend: BlendMode,
        stack: &Stack<'_>,
        current: &mut usize,
    ) {
        let offset = uniforms.push(&uniform);
        // the base clipped to and its mask
        let (clip, clip_mask) = clip.unwrap_or((&self.stroke_view, &self.stroke_view));
        // a fill shown over what is selected reads the selection where a stroke is read
        let stroke = match (uniform.stroke_mode, self.selection.as_ref()) {
            (STROKE_FILL | STROKE_FILL_LOCKED, Some(selection)) => &selection.view,
            _ => &self.stroke_view,
        };
        let first = stack.first.1;
        if blend == BlendMode::Normal || uniform.clipped == CLIP_BASE {
            let bind = self.quad_masked(device, [view, stroke, clip, &self.stroke_view], mask, clip_mask);
            let target = if *current == 0 { first } else { stack.second().1 };
            let mut pass = render_pass(encoder, "layer", target, wgpu::LoadOp::Load);
            scissor(&mut pass, rect);
            pass.set_pipeline(match uniform.clipped {
                // nothing below read (the backdrop bound is any)
                CLIP_BASE => &self.pipelines.blend,
                CLIP_ATOP => &self.pipelines.layer_atop,
                _ => &self.pipelines.layer,
            });
            pass.set_bind_group(0, &bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        } else {
            let second = stack.second().1;
            let (backdrop, target) = if *current == 0 { (first, second) } else { (second, first) };
            let bind = self.quad_masked(device, [view, stroke, clip, backdrop], mask, clip_mask);
            let mut pass = render_pass(encoder, "blend", target, wgpu::LoadOp::Load);
            scissor(&mut pass, rect);
            pass.set_pipeline(&self.pipelines.blend);
            pass.set_bind_group(0, &bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
            *current = 1 - *current;
        }
    }

    fn display(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        target: &Target<'_>,
        predicted: std::ops::Range<u32>,
        glass: Option<(Backdrop<'_>, f32)>,
    ) {
        let srgb = target.format.is_srgb();
        let Pipelines {
            display_module,
            display_pipeline_layout,
            display_lut_layout,
            surround_module,
            surround_pipeline_layout,
            surround_picture_module,
            overlay_module,
            stamp_layout,
            selection_module,
            veil_pipeline_layout,
            ..
        } = &*self.pipelines;
        let kept = self.pipelines.cache.as_ref();
        // the images a predicted tail reads, if they are a brush file's own
        let own_images =
            self.active.filter(|_| !predicted.is_empty()).and_then(|a| self.full_grain_bind(device, &a.style));
        let ScreenPipelines {
            display,
            surround: surround_pipelines,
            surround_picture: picture_pipelines,
            overlay,
            selection: selection_pipelines,
            frost,
            veil: veil_pipelines,
            ..
        } = &mut self.screen;
        let pipeline = display.entry(target.format).or_insert_with(|| {
            // over the surround, which shows through see-through parts (a hidden background)
            blended_pipeline(
                device,
                kept,
                display_lut_layout,
                display_module,
                "display",
                ("vs_display", "fs_display"),
                target.format,
                Some(PREMULTIPLIED_OVER),
            )
        });
        let (w, h) = (target.size.0.max(1) as f32, target.size.1.max(1) as f32);
        let to_clip = Affine { a: 2.0 / w, b: 0.0, c: 0.0, d: -2.0 / h, e: -1.0, f: 1.0 };
        let unit_to_canvas = Affine { a: self.width as f32, b: 0.0, c: 0.0, d: self.height as f32, e: 0.0, f: 0.0 };
        let m = unit_to_canvas.then(target.to_screen).then(to_clip);
        let offset = uniforms.push(
            &DisplayUniform::new(
                [m.a, m.b, m.c, m.d],
                [m.e, m.f, if srgb { 1.0 } else { 0.0 }, 0.0],
                target.convert,
                target.lut.is_some(),
            )
            .looking(target.look)
            .smoothed(&m, (w, h)),
        );
        let surround = target.surround.map(|c| if srgb { srgb_to_linear(c) } else { c });
        let clear =
            wgpu::Color { r: f64::from(surround[0]), g: f64::from(surround[1]), b: f64::from(surround[2]), a: 1.0 };
        // the surround's picture, where the target has one and says where it lies, in place of its grid
        let picture = target.grid.and_then(|g| g.picture).zip(self.surround_picture.as_ref()).map(|(at, (_, bind))| {
            let pipeline = picture_pipelines.entry(target.format).or_insert_with(|| {
                sampled_pipeline(
                    device,
                    kept,
                    display_pipeline_layout,
                    surround_picture_module,
                    "surround picture",
                    "vs_picture",
                    "fs_picture",
                    target.format,
                )
            });
            let [r, g, b] = target.surround;
            let offset = uniforms.push(&PictureUniform { v0: at, v1: [r, g, b, if srgb { 1.0 } else { 0.0 }] });
            (&*pipeline, bind, offset)
        });
        let grid = target.grid.filter(|_| picture.is_none()).map(|g| {
            let pipeline = surround_pipelines.entry(target.format).or_insert_with(|| {
                sampled_pipeline(
                    device,
                    kept,
                    surround_pipeline_layout,
                    surround_module,
                    "surround",
                    "vs_surround",
                    "fs_surround",
                    target.format,
                )
            });
            let offset = uniforms.push(&SurroundUniform {
                v0: [g.spacing, g.origin[0], g.origin[1], g.width],
                v1: [g.color[0], g.color[1], g.color[2], if srgb { 1.0 } else { 0.0 }],
                v2: [target.surround[0], target.surround[1], target.surround[2], g.top],
            });
            (&*pipeline, offset)
        });
        let mut pass = render_pass(encoder, "display", target.view, wgpu::LoadOp::Clear(clear));
        if let Some((picture_pipeline, bind, offset)) = picture {
            pass.set_pipeline(picture_pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }
        if let Some((grid_pipeline, offset)) = grid {
            pass.set_pipeline(grid_pipeline);
            pass.set_bind_group(0, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }
        pass.set_pipeline(pipeline);
        // a little short of the mark still counts, for a zoom that lands just under it
        let crisp = target.to_screen.scale_factor() >= target.crisp_from * 0.999;
        // what it shows: the composite, or while traced what the screen shows of it
        let (smooth_bind, crisp_bind) = match self.trace.as_ref().filter(|_| target.traced) {
            Some(t) => (&t.display_bind, &t.crisp_bind),
            None => (&self.display_bind, &self.crisp_bind),
        };
        pass.set_bind_group(0, if crisp { crisp_bind } else { smooth_bind }, &[]);
        pass.set_bind_group(1, &self.uniform_bind, &[offset]);
        pass.set_bind_group(2, target.lut.map_or(&self.identity_lut, |l| &l.bind), &[]);
        pass.draw(0..6, 0..1);

        // part of the canvas drawn again sharper, in its place
        if let Some(sharp) = self.sharp.as_ref() {
            let [x, y, w, h] = sharp.rect;
            let unit_to_rect = Affine { a: w, b: 0.0, c: 0.0, d: h, e: x, f: y };
            let m = unit_to_rect.then(target.to_screen).then(to_clip);
            let offset = uniforms.push(
                &DisplayUniform::new(
                    [m.a, m.b, m.c, m.d],
                    [m.e, m.f, if srgb { 1.0 } else { 0.0 }, 0.0],
                    target.convert,
                    target.lut.is_some(),
                )
                .looking(target.look),
            );
            pass.set_bind_group(0, &sharp.bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..6, 0..1);
        }

        // part of the canvas as it was, over it but for its hole
        if let Some(veil) = self.veil.as_ref() {
            let pipeline = veil_pipelines.entry(target.format).or_insert_with(|| {
                blended_pipeline(
                    device,
                    kept,
                    veil_pipeline_layout,
                    display_module,
                    "veil",
                    ("vs_veil", "fs_veil"),
                    target.format,
                    Some(PREMULTIPLIED_OVER),
                )
            });
            let r = veil.rect;
            let (x, y, w, h) = (r.x0 as f32, r.y0 as f32, r.width() as f32, r.height() as f32);
            let unit_to_rect = Affine { a: w, b: 0.0, c: 0.0, d: h, e: x, f: y };
            let m = unit_to_rect.then(target.to_screen).then(to_clip);
            let offset = uniforms.push(
                &DisplayUniform::new(
                    [m.a, m.b, m.c, m.d],
                    [m.e, m.f, if srgb { 1.0 } else { 0.0 }, 0.0],
                    target.convert,
                    target.lut.is_some(),
                )
                .looking(target.look),
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, if crisp { &veil.crisp } else { &veil.bind }, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.set_bind_group(2, target.lut.map_or(&self.identity_lut, |l| &l.bind), &[]);
            pass.set_bind_group(3, &veil.uniform_bind, &[]);
            // a cell at a time: those wholly in the hole draw nothing
            pass.draw(0..6, 0..(VEIL_GRID * VEIL_GRID) as u32);
        }

        // the selection: bands over what is not selected, or what is selected tinted or covered;
        // and the line where it fades out, as its feathering is dragged (alone without a look)
        let edge = self.selection_edge;
        let shown = target.selection.map(Some).or(edge.then_some(None));
        if let (Some(look), Some(selection), Some(inverse)) =
            (shown, &self.selection, unit_to_canvas.then(target.to_screen).inverse())
        {
            let multiply = matches!(look, Some(SelectionLook::Tint(_)));
            let pipeline = selection_pipelines.entry((target.format, multiply)).or_insert_with(|| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("selection"),
                    layout: Some(&*display_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: selection_module,
                        entry_point: Some("vs_selection"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: selection_module,
                        entry_point: Some("fs_selection"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: target.format,
                            blend: Some(if multiply { MULTIPLY } else { PREMULTIPLIED_OVER }),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: kept,
                })
            });
            let i = inverse;
            let srgb_flag = if srgb { 1.0 } else { 0.0 };
            let (m1_rest, v) = match look {
                Some(SelectionLook::Stripes(s)) => ([s.period.max(1.0), s.drift], [0.0, 0.0, 0.0, s.coverage]),
                Some(SelectionLook::Tint(c) | SelectionLook::Fill(c)) => ([1.0, 0.0], [c[0], c[1], c[2], 1.0]),
                // the line alone: in Color Fill's colour where it shows on the layer
                None => {
                    ([1.0, 0.0], self.fill_preview.map_or([0.0; 4], |f| [f.colour[0], f.colour[1], f.colour[2], 1.0]))
                }
            };
            let coloured_line = look.is_none() && self.fill_preview.is_some();
            let mode = match look {
                Some(SelectionLook::Stripes(_)) => 0.0,
                Some(SelectionLook::Tint(_)) => 1.0,
                Some(SelectionLook::Fill(_)) => 2.0,
                None => 3.0,
            };
            let offset = uniforms.push(&SelectionUniform {
                m0: [i.a, i.b, i.c, i.d],
                m1: [i.e, i.f, m1_rest[0], m1_rest[1]],
                v,
                mode: [mode, srgb_flag, if edge { 1.0 } else { 0.0 }, if coloured_line { 1.0 } else { 0.0 }],
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &selection.bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }

        // the predicted tail of a painting stroke, over the canvas
        let style = self.active.filter(|a| !a.pencil).map(|a| a.style).filter(|s| s.tool == StrokeTool::Paint);
        if let Some(style) = style.filter(|_| !predicted.is_empty()) {
            let overlay_pipeline = overlay.entry(target.format).or_insert_with(|| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("prediction"),
                    layout: Some(stamp_layout),
                    vertex: wgpu::VertexState {
                        module: overlay_module,
                        entry_point: Some("vs_overlay"),
                        compilation_options: Default::default(),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: size_of::<StampInstance>() as u64,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &STAMP_ATTRIBUTES,
                        })],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: overlay_module,
                        entry_point: Some("fs_overlay"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: target.format,
                            blend: Some(PREMULTIPLIED_OVER),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: kept,
                })
            });
            let c = target.to_screen.then(to_clip);
            let offset = uniforms.push(&OverlayUniform {
                m0: [c.a, c.b, c.c, c.d],
                m1: [c.e, c.f, target.to_screen.scale_factor(), style.hardness.clamp(0.0, 1.0)],
                color: {
                    let [r, g, b] = convert_colour(style.color, target.convert);
                    [r, g, b, style.opacity.clamp(0.0, 1.0)]
                },
                shape: style.shape.map_or(-1, |s| s as i32),
                srgb: u32::from(srgb),
                shape_lod_cap: style.shape_lod_cap,
                _pad: 0,
            });
            let size = size_of::<StampInstance>() as u64;
            pass.set_pipeline(overlay_pipeline);
            pass.set_bind_group(0, &self.uniform_bind, &[offset]);
            pass.set_bind_group(1, own_images.as_ref().unwrap_or(&self.brush_bind), &[]);
            pass.set_vertex_buffer(
                0,
                self.stamp_buffer.slice(u64::from(predicted.start) * size..u64::from(predicted.end) * size),
            );
            pass.draw(0..6, 0..predicted.end - predicted.start);
        }

        // the glass, over everything
        if let (Some((backdrop, k)), Some(small), Some(frost)) =
            (glass, self.backdrop.as_ref(), frost.get(&target.format))
        {
            draw_glass(&mut pass, frost, small, &self.uniform_bind, uniforms, backdrop, target.size, k);
        }
    }

    /// The picture shown round the canvas where a target's grid says (see [`SurroundGrid::picture`]):
    /// `width` × `height` straight sRGB RGBA8 rows from the top, known by `id` (none takes it away).
    /// One bigger than the GPU takes is left out.
    pub fn set_surround_picture(&mut self, gpu: &Gpu, id: u64, picture: Option<(u32, u32, &[u8])>) {
        self.surround_picture = None;
        let Some((width, height, rgba)) = picture else { return };
        let most = gpu.device.limits().max_texture_dimension_2d;
        let fits = width > 0 && height > 0 && width <= most && height <= most;
        if !fits || rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
            return;
        }
        let device = &gpu.device;
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("surround picture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(height) },
            size,
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("surround picture"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind = sampled_bind(device, &self.pipelines.sampled_layout, &view, &sampler);
        self.surround_picture = Some((id, bind));
    }

    /// The id of the picture shown round the canvas, if it has one.
    pub fn surround_picture_id(&self) -> Option<u64> {
        self.surround_picture.as_ref().map(|(id, _)| *id)
    }

    /// Frosted panels over a picture something else drew on `target` (a model): `scene` draws it
    /// again into the view it is given (of the target's format, cleared, the size given), small,
    /// and that is blurred and drawn into each region of the target.
    #[allow(clippy::too_many_arguments)]
    pub fn frost_over(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        size: (u32, u32),
        surround: [f32; 3],
        backdrop: Backdrop<'_>,
        scene: SmallScene<'_>,
    ) {
        if (backdrop.regions.is_empty() && backdrop.windows.is_empty()) || backdrop.sigma <= 0.0 {
            return;
        }
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frost") });
        let mut uniforms = UniformData::default();
        let target = Target {
            view: target,
            format,
            size,
            to_screen: Affine::IDENTITY,
            surround,
            grid: None,
            selection: None,
            backdrop: None,
            convert: None,
            lut: None,
            crisp_from: f32::INFINITY,
            look: None,
            traced: false,
        };
        let k = self.frost_ready(&gpu.device, &mut encoder, &mut uniforms, &target, backdrop, Some(scene));
        if let (Some(small), Some(frost)) = (self.backdrop.as_ref(), self.screen.frost.get(&target.format)) {
            let mut pass = render_pass(&mut encoder, "frost", target.view, wgpu::LoadOp::Load);
            draw_glass(&mut pass, frost, small, &self.uniform_bind, &mut uniforms, backdrop, target.size, k);
        }
        self.write_uniforms(gpu, &uniforms);
        gpu.queue.submit([encoder.finish()]);
    }

    /// Frosted panels: the canvas and its surround (or what `other` draws) drawn again, small, and
    /// blurred, for [`draw_glass`]. Returns how many times smaller it is.
    fn frost_ready(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        uniforms: &mut UniformData,
        target: &Target<'_>,
        backdrop: Backdrop<'_>,
        other: Option<SmallScene<'_>>,
    ) -> f32 {
        let k = (backdrop.sigma / self.backdrop_texels).floor().clamp(1.0, 16.0);
        let size = ((target.size.0 as f32 / k).ceil() as u32, (target.size.1 as f32 / k).ceil() as u32);
        if self.backdrop.as_ref().is_none_or(|b| b.size != size || b.format != target.format) {
            self.backdrop =
                Some(BackdropGpu::new(device, &self.pipelines.sampled_layout, &self.sampler, size, target.format));
        }
        // blurred across this many target pixels each way (and a window's tent, a texel more)
        let sigma = backdrop.sigma / k;
        let radius = (sigma * 3.0).ceil().min(64.0);
        let made = FrostMade {
            to_screen: target.to_screen,
            k,
            sigma,
            surround: target.surround,
            convert: target.convert,
            lut: target.lut.map(|l| l.id),
            look: target.look,
        };
        // the scene as drawn last still shows where the glass is: kept (another's scene never is)
        let reach = (radius + 2.0) * k;
        let near = self.frost_stale.intersect(self.full());
        let kept = other.is_none()
            && self.backdrop.as_ref().is_some_and(|b| b.made == Some(made))
            && !reaches_glass(near, target.to_screen, reach, backdrop);
        if kept {
            return k;
        }
        let Some(small) = self.backdrop.as_mut() else { return k };
        small.made = other.is_none().then_some(made);
        self.frost_stale = IRect::EMPTY;
        self.frosts += 1;
        let Some(small) = self.backdrop.as_ref() else { return k };
        let srgb = target.format.is_srgb();
        let Pipelines { display_module, display_pipeline_layout, display_lut_layout, backdrop_module, .. } =
            &*self.pipelines;
        let kept = self.pipelines.cache.as_ref();
        let ScreenPipelines { display, blur, frost, .. } = &mut self.screen;
        let display = display.entry(target.format).or_insert_with(|| {
            // over the surround, which shows through see-through parts (a hidden background)
            blended_pipeline(
                device,
                kept,
                display_lut_layout,
                display_module,
                "display",
                ("vs_display", "fs_display"),
                target.format,
                Some(PREMULTIPLIED_OVER),
            )
        });
        let blur = blur.entry(target.format).or_insert_with(|| {
            sampled_pipeline(
                device,
                kept,
                display_pipeline_layout,
                backdrop_module,
                "blur",
                "vs_full",
                "fs_blur",
                target.format,
            )
        });
        frost.entry(target.format).or_insert_with(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("frost"),
                layout: Some(&*display_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: backdrop_module,
                    entry_point: Some("vs_frost"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: backdrop_module,
                    entry_point: Some("fs_frost"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target.format,
                        blend: Some(PREMULTIPLIED_OVER),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: kept,
            })
        });

        // the scene, small: the surround and the canvas (its grid lines and the selection's look
        // would not show through the blur)
        let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
        let to_clip = Affine { a: 2.0 / w, b: 0.0, c: 0.0, d: -2.0 / h, e: -1.0, f: 1.0 };
        let unit_to_canvas = Affine { a: self.width as f32, b: 0.0, c: 0.0, d: self.height as f32, e: 0.0, f: 0.0 };
        let shrink = Affine { a: 1.0 / k, b: 0.0, c: 0.0, d: 1.0 / k, e: 0.0, f: 0.0 };
        let m = unit_to_canvas.then(target.to_screen).then(shrink).then(to_clip);
        let offset = uniforms.push(
            &DisplayUniform::new(
                [m.a, m.b, m.c, m.d],
                [m.e, m.f, if srgb { 1.0 } else { 0.0 }, 0.0],
                target.convert,
                target.lut.is_some(),
            )
            .looking(target.look)
            .smoothed(&m, (w, h)),
        );
        let surround = target.surround.map(|c| if srgb { srgb_to_linear(c) } else { c });
        let clear =
            wgpu::Color { r: f64::from(surround[0]), g: f64::from(surround[1]), b: f64::from(surround[2]), a: 1.0 };
        if let Some(draw) = other {
            draw(encoder, &small.views[0], size);
        } else {
            let mut pass = render_pass(encoder, "backdrop scene", &small.views[0], wgpu::LoadOp::Clear(clear));
            pass.set_pipeline(display);
            let shown = self.trace.as_ref().filter(|_| target.traced);
            pass.set_bind_group(0, shown.map_or(&self.display_bind, |t| &t.display_bind), &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.set_bind_group(2, target.lut.map_or(&self.identity_lut, |l| &l.bind), &[]);
            pass.draw(0..6, 0..1);
        }
        // blurred across, then down
        for (from, to, step) in
            [(&small.binds[0], &small.views[1], [1.0 / w, 0.0]), (&small.binds[1], &small.views[2], [0.0, 1.0 / h])]
        {
            let offset =
                uniforms.push(&BackdropUniform { v0: [step[0], step[1], sigma, radius], v1: [0.0; 4], v2: [0.0; 4] });
            let mut pass = render_pass(encoder, "backdrop blur", to, wgpu::LoadOp::Clear(clear));
            pass.set_pipeline(blur);
            pass.set_bind_group(0, from, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }
        k
    }

    /// A layer scaled to fit `max_side` pixels (premultiplied). Runs what is queued first, then
    /// waits for the GPU (see [`Canvas::start_layer_thumbnail`] for the same with the waits left
    /// to the caller).
    pub fn layer_thumbnail(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        id: LayerId,
        max_side: u32,
    ) -> Result<Thumbnail, GpuError> {
        match self.start_layer_thumbnail(gpu, doc, id, max_side)? {
            LayerThumbnailStep::Ready(t) => Ok(t),
            LayerThumbnailStep::Coarse { pending, mask } => {
                let coarse = pending.pixels()?;
                self.start_layer_thumbnail_fine(gpu, id, &coarse, mask, max_side)?.pixels()
            }
        }
    }

    /// [`Canvas::layer_thumbnail`]'s first step: the picture already (a parked layer's), or a
    /// coarse copy of the layer on its way back (8 pixels to one, fine enough not to miss a dot),
    /// for the caller to wait for with whatever guards the canvas let go, then hand to
    /// [`Canvas::start_layer_thumbnail_fine`].
    pub fn start_layer_thumbnail(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        id: LayerId,
        max_side: u32,
    ) -> Result<LayerThumbnailStep, GpuError> {
        self.render(gpu, doc, None);
        let mask = doc.layer(id).is_some_and(|l| l.kind == LayerKind::Mask);
        if let Some(p) = self.parked_pictures(id, max_side).filter(|_| !mask) {
            return Ok(LayerThumbnailStep::Ready(shrink(p.drawn.as_ref().unwrap_or(&p.whole), max_side)));
        }
        self.restore_all(gpu, [id], false);
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        let side = (self.width.max(self.height) / 8).clamp(64, 2048);
        Ok(LayerThumbnailStep::Coarse { pending: self.start_sample_view(gpu, &layer.view, self.full(), side), mask })
    }

    /// [`Canvas::layer_thumbnail`]'s second step, with the coarse copy back: the read of the
    /// region it is painted in (or all of it, if nothing showed), cut to what is painted there
    /// once it is back.
    pub fn start_layer_thumbnail_fine(
        &mut self,
        gpu: &Gpu,
        id: LayerId,
        coarse: &Thumbnail,
        mask: bool,
        max_side: u32,
    ) -> Result<FineThumbnail, GpuError> {
        // parked again meanwhile, perhaps
        self.restore_all(gpu, [id], false);
        let full = self.full();
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        // a mask is white where nothing is painted on it
        let bounds: fn(&Thumbnail) -> Option<[u32; 4]> = if mask { ink_bounds } else { alpha_bounds };
        let Some([x0, y0, x1, y1]) = bounds(coarse) else {
            return Ok(FineThumbnail {
                pending: self.start_sample_view(gpu, &layer.view, full, max_side),
                cut_mask: None,
            });
        };
        let (sx, sy) =
            (self.width as f32 / coarse.width.max(1) as f32, self.height as f32 / coarse.height.max(1) as f32);
        let rect = IRect {
            x0: ((x0 as f32 - 1.0) * sx).floor() as i32,
            y0: ((y0 as f32 - 1.0) * sy).floor() as i32,
            x1: ((x1 as f32 + 1.0) * sx).ceil() as i32,
            y1: ((y1 as f32 + 1.0) * sy).ceil() as i32,
        }
        .intersect(full);
        Ok(FineThumbnail { pending: self.start_sample_view(gpu, &layer.view, rect, max_side), cut_mask: Some(mask) })
    }

    /// `rect` of a layer box-filtered to fit `max_side` pixels (never enlarged), read back.
    fn sample_layer(&self, gpu: &Gpu, id: LayerId, rect: IRect, max_side: u32) -> Result<Thumbnail, GpuError> {
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        self.sample_view(gpu, &layer.view, rect, max_side)
    }

    /// Each paint layer's coverage (alpha, 0 to 255) at canvas pixel (`x`, `y`), in the
    /// document's order; none for a point off the canvas.
    pub fn alphas_at(&mut self, gpu: &Gpu, doc: &mut Document, x: u32, y: u32) -> Result<Vec<(LayerId, u8)>, GpuError> {
        self.start_alphas_at(gpu, doc, x, y).alphas()
    }

    /// [`Canvas::alphas_at`] started: the layers' pixels there are copied back while the canvas is
    /// let go, and waited for by [`PendingAlphas::alphas`] (a touch picking a layer needn't hold the
    /// canvas while the GPU finishes what it was given before).
    pub fn start_alphas_at(&mut self, gpu: &Gpu, doc: &mut Document, x: u32, y: u32) -> PendingAlphas {
        if x >= self.width || y >= self.height {
            return PendingAlphas::default();
        }
        self.render(gpu, doc, None);
        let paint: Vec<LayerId> = doc.layers().iter().filter(|l| l.kind == LayerKind::Paint).map(|l| l.id).collect();
        let ids: Vec<LayerId> = paint.iter().copied().filter(|id| self.layers.contains_key(id)).collect();
        // a parked layer's from its small picture
        let parked: HashMap<LayerId, u8> = paint
            .iter()
            .filter(|id| !self.layers.contains_key(*id))
            .filter_map(|id| {
                let w = &self.pictures.get(id)?.whole;
                let px = (u64::from(x) * u64::from(w.width) / u64::from(self.width.max(1))) as usize;
                let py = (u64::from(y) * u64::from(w.height) / u64::from(self.height.max(1))) as usize;
                Some((*id, *w.rgba.get((py * w.width as usize + px) * 4 + 3)?))
            })
            .collect();
        if ids.is_empty() {
            return PendingAlphas { paint, ids, parked, read: None };
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut pixels: Vec<u8> = Vec::new();
            for id in &ids {
                let Some(layer) = self.layers.get(id) else { continue };
                let at = IRect { x0: x as i32, y0: y as i32, x1: x as i32 + 1, y1: y as i32 + 1 };
                match crate::web::read(gpu, &layer.texture, at).pixels() {
                    Ok(pixel) => pixels.extend(pixel.iter().copied().chain(std::iter::repeat(0)).take(4)),
                    Err(e) => return PendingAlphas { paint, ids, parked, read: Some(Readback::Failed(format!("{e:?}"))) },
                }
            }
            return PendingAlphas { paint, ids, parked, read: Some(Readback::Ready(pixels)) };
        }
        // one pixel of each layer, each in its own 256-byte row of a buffer
        let size = 256 * ids.len() as u64;
        let buffer = gpu.readback_buffer(size);
        let mut encoder =
            gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("layer pixels") });
        for (i, id) in ids.iter().enumerate() {
            let Some(layer) = self.layers.get(id) else { continue };
            gpu.copy_texture_to_buffer(
                &mut encoder,
                copy_at(&layer.texture, i32::try_from(x).unwrap_or(0), i32::try_from(y).unwrap_or(0)),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 256 * i as u64,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(1),
                    },
                },
                extent(1, 1),
            );
        }
        gpu.queue.submit([encoder.finish()]);
        let (tx, rx) = mpsc::channel();
        buffer.slice(..size).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        // each layer's pixel the first 4 bytes of its row
        let read = Readback::Copying {
            device: gpu.device.clone(),
            lost: gpu.lost.clone(),
            buffer,
            size,
            kept: gpu.readbacks.clone(),
            row: 4,
            padded: 256,
            mapped: rx,
        };
        PendingAlphas { paint, ids, parked, read: Some(read) }
    }

    /// Layer `id` over the whole canvas (not cropped to what is drawn) fitted to `max_side`, as
    /// Animation Assist's timeline shows a frame.
    pub fn layer_picture(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        id: LayerId,
        max_side: u32,
    ) -> Result<Thumbnail, GpuError> {
        self.render(gpu, doc, None);
        if let Some(p) = self.parked_pictures(id, max_side) {
            return Ok(shrink(&p.whole, max_side));
        }
        self.restore_all(gpu, [id], false);
        let full = self.full();
        self.sample_layer(gpu, id, full, max_side)
    }

    /// The picture as it shows (while the caches are remade, as it was), scaled to fit
    /// `max_side` pixels: quick enough to ask for while it is drawn on.
    pub fn composite_thumbnail(&mut self, gpu: &Gpu, doc: &mut Document, max_side: u32) -> Result<Thumbnail, GpuError> {
        // while the caches are remade a render leaves the picture as it is: none, so this never
        // does that work (on the main thread, as the artwork closes)
        if !self.busy() {
            self.render(gpu, doc, None);
        }
        self.sample_view(gpu, &self.composite_view, self.full(), max_side)
    }

    /// [`Canvas::composite_thumbnail`] without the layers `left_out` (a time-lapse frame leaves
    /// private layers out), as [`Canvas::read_composite_without`] makes the picture; the canvas's
    /// own composite is made again after, whole (a frame is taken after every change: left to
    /// later renders, a large canvas would show without those layers for a moment each time).
    pub fn composite_thumbnail_without(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        max_side: u32,
        left_out: &[LayerId],
    ) -> Result<Thumbnail, GpuError> {
        if left_out.is_empty() {
            return self.composite_thumbnail(gpu, doc, max_side);
        }
        // the work queued done first, as it may change `doc`
        self.render(gpu, doc, None);
        let mut shown = doc.clone();
        for &id in left_out {
            shown.set_visible(id, false);
        }
        self.invalidate();
        self.render_finished(gpu, &mut shown);
        let thumbnail = self.start_sample_view(gpu, &self.composite_view, self.full(), max_side);
        self.invalidate();
        self.render_finished(gpu, doc);
        thumbnail.pixels()
    }

    /// [`Canvas::composite_thumbnail_without`] started: the picture's copy queued, its pixels to be
    /// waited for once whatever guards the canvas is let go (a time-lapse frame, taken after each
    /// change, would otherwise hold the next touches up while the GPU copies it).
    pub fn start_composite_thumbnail_without(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        max_side: u32,
        left_out: &[LayerId],
    ) -> PendingThumbnail {
        if left_out.is_empty() {
            if !self.busy() {
                self.render(gpu, doc, None);
            }
            return self.start_sample_view(gpu, &self.composite_view, self.full(), max_side);
        }
        self.render(gpu, doc, None);
        let mut shown = doc.clone();
        for &id in left_out {
            shown.set_visible(id, false);
        }
        self.invalidate();
        self.render_finished(gpu, &mut shown);
        let thumbnail = self.start_sample_view(gpu, &self.composite_view, self.full(), max_side);
        self.invalidate();
        self.render_finished(gpu, doc);
        thumbnail
    }

    /// `rect` of a texture box-filtered to fit `max_side` pixels (never enlarged), read back.
    fn sample_view(
        &self,
        gpu: &Gpu,
        source: &wgpu::TextureView,
        rect: IRect,
        max_side: u32,
    ) -> Result<Thumbnail, GpuError> {
        self.start_sample_view(gpu, source, rect, max_side).pixels()
    }

    /// [`Canvas::sample_view`] started: the copy back queued, the pixels waited for later.
    fn start_sample_view(&self, gpu: &Gpu, source: &wgpu::TextureView, rect: IRect, max_side: u32) -> PendingThumbnail {
        let side = max_side.clamp(1, 2048) as f32;
        let (rw, rh) = (rect.width().max(1) as f32, rect.height().max(1) as f32);
        let scale = (side / rw).min(side / rh).min(1.0);
        let (w, h) = (((rw * scale).round() as u32).max(1), ((rh * scale).round() as u32).max(1));
        let small = texture(&gpu.device, "thumbnail", w, h, LAYER_FORMAT);
        let view = small.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = sampled_bind(&gpu.device, &self.pipelines.sampled_layout, source, &self.sampler);
        let mut data = UniformData::default();
        // the target size and the source pixels each target pixel covers; the source rectangle
        let (cw, ch) = (self.width.max(1) as f32, self.height.max(1) as f32);
        let offset = data.push(&DisplayUniform::new(
            [w as f32, h as f32, rw / w as f32, rh / h as f32],
            [rect.x0 as f32 / cw, rect.y0 as f32 / ch, rw / cw, rh / ch],
            None,
            false,
        ));
        let mut encoder =
            gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("thumbnail") });
        {
            let mut pass = render_pass(&mut encoder, "thumbnail", &view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
            pass.set_pipeline(&self.pipelines.thumb);
            pass.set_bind_group(0, &bind, &[]);
            pass.set_bind_group(1, &self.uniform_bind, &[offset]);
            pass.draw(0..3, 0..1);
        }
        self.write_uniforms(gpu, &data);
        gpu.queue.submit([encoder.finish()]);
        PendingThumbnail { width: w, height: h, read: start_reading(gpu, &small, w, h) }
    }

    /// Layer `id` of canvas `from` (on the same device) as this canvas's, its pixels moved by
    /// whole pixels: this canvas's (x, y) is `from`'s (x + `offset.0`, y + `offset.1`), clear
    /// where that is off `from`. Copied on the GPU; false (nothing done) if `from` has no texture
    /// for it (a parked layer). Not an undo step.
    pub fn copy_layer_from(&mut self, gpu: &Gpu, from: &Canvas, id: LayerId, offset: (i64, i64)) -> bool {
        let Some(source) = from.layers.get(&id) else { return false };
        if !self.layers.contains_key(&id) {
            let texture = texture(&gpu.device, "layer", self.width, self.height, LAYER_FORMAT);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.layers.insert(id, LayerGpu { texture, view });
        }
        self.touched(id);
        self.let_go_caches(false);
        self.parked.remove(&id);
        self.pictures.remove(&id);
        let Some(layer) = self.layers.get(&id) else { return false };
        // the part of this canvas that falls on `from`
        let clamp = |v: i64, hi: u32| v.clamp(0, i64::from(hi));
        let (x0, x1) = (clamp(-offset.0, self.width), clamp(i64::from(from.width) - offset.0, self.width));
        let (y0, y1) = (clamp(-offset.1, self.height), clamp(i64::from(from.height) - offset.1, self.height));
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("crop") });
        // what was there first cleared (a layer made just now is clear already)
        drop(render_pass(&mut encoder, "crop clear", &layer.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)));
        if x1 > x0 && y1 > y0 {
            let at = |v: i64| i32::try_from(v).unwrap_or(0);
            encoder.copy_texture_to_texture(
                copy_at(&source.texture, at(x0 + offset.0), at(y0 + offset.1)),
                copy_at(&layer.texture, at(x0), at(y0)),
                extent(u32::try_from(x1 - x0).unwrap_or(0), u32::try_from(y1 - y0).unwrap_or(0)),
            );
        }
        gpu.queue.submit([encoder.finish()]);
        self.invalidate();
        true
    }

    /// Layer `id` of canvas `from` (on the same device) seen through a crop as this canvas's:
    /// each pixel's middle mapped onto `from` by `to_old` (a, b, c, d, e, f: x' = a x + c y + e,
    /// y' = b x + d y + f), bilinear, clear past its edges, as the engine's crop resamples on the
    /// CPU. Drawn on the GPU; false (nothing done) if `from` has no texture for it (a parked
    /// layer). Not an undo step.
    pub fn resample_layer_from(&mut self, gpu: &Gpu, from: &Canvas, id: LayerId, to_old: [f32; 6]) -> bool {
        let Some(source) = from.layers.get(&id) else { return false };
        if !self.layers.contains_key(&id) {
            let texture = texture(&gpu.device, "layer", self.width, self.height, LAYER_FORMAT);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.layers.insert(id, LayerGpu { texture, view });
        }
        self.touched(id);
        self.let_go_caches(false);
        self.parked.remove(&id);
        self.pictures.remove(&id);
        let Some(layer) = self.layers.get(&id) else { return false };
        let [a, b, c, d, e, f] = to_old;
        let map = buffer_init(
            &gpu.device,
            "crop",
            bytemuck::cast_slice(&[a, b, c, d, e, f, 0.0, 0.0]),
            wgpu::BufferUsages::UNIFORM,
        );
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("crop"),
            layout: &self.pipelines.crop_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&source.view) },
                wgpu::BindGroupEntry { binding: 1, resource: map.as_entire_binding() },
            ],
        });
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("crop") });
        let mut pass = render_pass(&mut encoder, "crop", &layer.view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
        pass.set_pipeline(&self.pipelines.crop);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        gpu.queue.submit([encoder.finish()]);
        self.invalidate();
        true
    }

    /// Replaces a layer's pixels (premultiplied RGBA8, the canvas's size, rows top to bottom), for
    /// opening a saved artwork. Not an undo step.
    pub fn upload_layer(&mut self, gpu: &Gpu, id: LayerId, rgba: &[u8]) -> Result<(), GpuError> {
        self.upload_layer_part(gpu, id, self.full(), rgba)
    }

    /// [`Canvas::upload_layer`] for the pixels inside `rect` only (`part`, its rows): for a layer
    /// with nothing on it elsewhere (a new one). Not an undo step.
    pub fn upload_layer_part(&mut self, gpu: &Gpu, id: LayerId, rect: IRect, part: &[u8]) -> Result<(), GpuError> {
        let expected = rect.width() as usize * rect.height() as usize * 4;
        if rect.is_empty() || rect.intersect(self.full()) != rect || part.len() != expected {
            return Err(GpuError::Readback(format!("layer {id:?}: {} bytes, expected {expected}", part.len())));
        }
        self.put_layer_pixels(gpu, id, Some(rect), part, 0, rect.width() * 4);
        Ok(())
    }

    /// [`Canvas::upload_layer`] for a layer as just made (clear): of `rgba`, the canvas's size,
    /// only `painted` is sent (where it isn't clear; none: nothing is). Not an undo step.
    pub fn upload_layer_painted(
        &mut self,
        gpu: &Gpu,
        id: LayerId,
        rgba: &[u8],
        painted: Option<IRect>,
    ) -> Result<(), GpuError> {
        let full = self.full();
        let expected = full.width() as usize * full.height() as usize * 4;
        if rgba.len() != expected {
            return Err(GpuError::Readback(format!("layer {id:?}: {} bytes, expected {expected}", rgba.len())));
        }
        let rect = painted.map(|r| r.intersect(full)).filter(|r| !r.is_empty());
        // the box's first pixel, read with the whole picture's rows
        let offset = rect
            .map_or(0, |r| (u64::from(r.y0.max(0) as u32) * u64::from(self.width) + u64::from(r.x0.max(0) as u32)) * 4);
        self.put_layer_pixels(gpu, id, rect, rgba, offset, self.width * 4);
        Ok(())
    }

    /// Writes `data` (from `offset`, rows `row` bytes apart) into layer `id` within `rect` (none:
    /// nothing written, the layer made if it wasn't), the layer made if it wasn't, its compressed
    /// copy and the caches let go.
    fn put_layer_pixels(&mut self, gpu: &Gpu, id: LayerId, rect: Option<IRect>, data: &[u8], offset: u64, row: u32) {
        if !self.layers.contains_key(&id) {
            let texture = texture(&gpu.device, "layer", self.width, self.height, LAYER_FORMAT);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.layers.insert(id, LayerGpu { texture, view });
        }
        self.touched(id);
        self.let_go_caches(false);
        // its compressed copy no longer what it holds
        self.parked.remove(&id);
        self.pictures.remove(&id);
        self.invalidate();
        let (Some(layer), Some(rect)) = (self.layers.get(&id), rect) else { return };
        // sent now, so many layers in a row (an artwork opening, a moving picture pasted) go up
        // through the same buffer
        self.upload_now(gpu, &layer.texture, rect, data, offset as usize, row as usize);
    }

    /// Copies `rect` of `texture` from `data` (from `offset`, rows `row` bytes apart) in
    /// `encoder`, through an upload buffer: returns it, to give back once `encoder` is sent.
    #[allow(clippy::too_many_arguments)]
    fn upload(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        rect: IRect,
        data: &[u8],
        offset: usize,
        row: usize,
    ) -> Option<wgpu::Buffer> {
        let data = data.get(offset..).unwrap_or_default();
        self.upload_texels(device, encoder, texture, rect, data, row, 4)
    }

    /// [`Canvas::upload`] of texels `texel` bytes each, from `data`'s start.
    #[allow(clippy::too_many_arguments)]
    fn upload_texels(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        rect: IRect,
        data: &[u8],
        row: usize,
        texel: usize,
    ) -> Option<wgpu::Buffer> {
        let (w, h) = (rect.width(), rect.height());
        let last = (h as usize).saturating_sub(1) * row + w as usize * texel;
        if w == 0 || h == 0 || data.len() < last {
            log::error!("an upload of {w} x {h} given {} bytes", data.len());
            return None;
        }
        // copies from a buffer take rows 256 bytes apart
        let stride = (w * texel as u32).div_ceil(256) * 256;
        let size = u64::from(stride) * u64::from(h);
        let buffer = self.uploads.take(device, size);
        {
            let Ok(mut view) = buffer.slice(..size).get_mapped_range_mut() else {
                log::error!("an upload buffer wasn't mapped");
                return None;
            };
            let (wide, stride) = (w as usize * texel, stride as usize);
            for y in 0..h as usize {
                let from = y * row;
                if let Some(src) = data.get(from..from + wide) {
                    view.slice(y * stride..y * stride + wide).copy_from_slice(src);
                }
            }
        }
        buffer.unmap();
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(h) },
            },
            copy_at(texture, rect.x0, rect.y0),
            extent(w, h),
        );
        Some(buffer)
    }

    /// [`Canvas::upload`] sent at once, ahead of whatever is recorded but not yet sent.
    fn upload_now(&self, gpu: &Gpu, texture: &wgpu::Texture, rect: IRect, data: &[u8], offset: usize, row: usize) {
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("upload") });
        let used = self.upload(&gpu.device, &mut encoder, texture, rect, data, offset, row);
        gpu.queue.submit([encoder.finish()]);
        if let Some(buffer) = used {
            self.uploads.give_back(buffer);
        }
    }

    /// A colour table for [`Target::lut`] from `lut` (its first three outputs, 0..1 encoded).
    pub fn display_lut(&self, gpu: &Gpu, lut: &procraft_engine::cms::Lut) -> DisplayLut {
        let rgba: Vec<u8> = lut
            .values
            .chunks(lut.outputs.max(1))
            .flat_map(|v| {
                let c = |k: usize| (v.get(k).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                [c(0), c(1), c(2), 255]
            })
            .collect();
        static MADE: AtomicU64 = AtomicU64::new(0);
        let id = MADE.fetch_add(1, Ordering::Relaxed);
        DisplayLut { bind: lut_bind(gpu, &self.pipelines.lut_layout, lut.grid as u32, &rgba), id }
    }

    /// The composite's pixels (premultiplied RGBA8, rows top to bottom) as last rendered: after
    /// [`Canvas::render_finished`], the picture as it is. Waits for the GPU.
    pub fn read_composite(&self, gpu: &Gpu) -> Result<Vec<u8>, GpuError> {
        read_texture(gpu, &self.composite, self.width, self.height)
    }

    /// The composite's pixel at canvas pixel (`x`, `y`) as last rendered (premultiplied RGBA8);
    /// none off the canvas. Waits for the GPU.
    pub fn read_composite_pixel(&self, gpu: &Gpu, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let (x, y) = (i32::try_from(x).ok()?, i32::try_from(y).ok()?);
        let px = start_reading_part(gpu, &self.composite, IRect::new(x, y, x + 1, y + 1)).pixels().ok()?;
        Some([*px.first()?, *px.get(1)?, *px.get(2)?, *px.get(3)?])
    }

    /// The composite's pixels as they would be without the layers `left_out` (the gallery's
    /// thumbnail leaves private layers out); the canvas's own composite is made again after.
    pub fn read_composite_without(
        &mut self,
        gpu: &Gpu,
        doc: &mut Document,
        left_out: &[LayerId],
    ) -> Result<Vec<u8>, GpuError> {
        self.render_finished(gpu, doc);
        if left_out.is_empty() {
            return self.read_composite(gpu);
        }
        let mut shown = doc.clone();
        for &id in left_out {
            shown.set_visible(id, false);
        }
        self.invalidate();
        self.render_finished(gpu, &mut shown);
        let read = self.read_composite(gpu);
        self.invalidate();
        self.render(gpu, doc, None);
        read
    }

    /// The composite's pixels as they would be without the background (see-through where no
    /// layer is painted): what the layers seen hold together. Made as
    /// [`Canvas::read_composite_without`] makes its own.
    pub fn read_composite_without_background(&mut self, gpu: &Gpu, doc: &mut Document) -> Result<Vec<u8>, GpuError> {
        self.render_finished(gpu, doc);
        if !doc.background_visible {
            return self.read_composite(gpu);
        }
        let mut shown = doc.clone();
        shown.background_visible = false;
        self.invalidate();
        self.render_finished(gpu, &mut shown);
        let read = self.read_composite(gpu);
        self.invalidate();
        self.render(gpu, doc, None);
        read
    }

    /// Starts reading a layer's pixels back (premultiplied RGBA8): see [`Readback`].
    pub fn start_reading_layer(&self, gpu: &Gpu, id: LayerId) -> Result<Readback, GpuError> {
        // a parked layer's compressed rows taken as they are, decoded once the pixels are waited for
        if let Some(parked) = self.parked.get(&id).filter(|_| !self.layers.contains_key(&id)) {
            return Ok(Readback::Packed(Packed { parked: parked.clone(), width: self.width, height: self.height }));
        }
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        Ok(start_reading(gpu, &layer.texture, self.width, self.height))
    }

    /// Starts reading the composite back as it would be without the layers `left_out`, as
    /// [`Canvas::read_composite_without`] does: see [`Readback`].
    pub fn start_reading_composite_without(&mut self, gpu: &Gpu, doc: &mut Document, left_out: &[LayerId]) -> Readback {
        self.render_finished(gpu, doc);
        if left_out.is_empty() {
            return start_reading(gpu, &self.composite, self.width, self.height);
        }
        let mut shown = doc.clone();
        for &id in left_out {
            shown.set_visible(id, false);
        }
        self.invalidate();
        self.render_finished(gpu, &mut shown);
        // copied before the composite is made again below
        let read = start_reading(gpu, &self.composite, self.width, self.height);
        self.invalidate();
        self.render(gpu, doc, None);
        read
    }

    /// Where each of `layers` is painted: the box around its pixels that aren't clear, none for one
    /// with nothing on it (or not on the canvas). Found on the GPU, which sends back only a few
    /// bytes a row and column; a parked layer's is known already. Waits for the GPU.
    pub fn painted_boxes(&self, gpu: &Gpu, layers: &[LayerId]) -> Vec<Option<IRect>> {
        self.painted_boxes_or_why(gpu, layers).into_iter().map(|b| b.ok().flatten()).collect()
    }

    /// [`Canvas::painted_boxes`], an error where the GPU didn't say (rather than nothing painted).
    pub fn painted_boxes_or_why(&self, gpu: &Gpu, layers: &[LayerId]) -> Vec<Result<Option<IRect>, GpuError>> {
        let sources = layers
            .iter()
            .map(|id| match self.layers.get(id) {
                Some(layer) => Ok(gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("bounds"),
                    layout: &self.pipelines.bounds_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&layer.view),
                    }],
                })),
                None => Err(self.parked.get(id).and_then(|p| p.rect)),
            })
            .collect();
        self.boxes(gpu, sources, [&self.pipelines.bounds_rows, &self.pipelines.bounds_columns])
    }

    /// Where the layers being transformed or adjusted differ from their copies from when it
    /// began, all drawn so far: the box around the pixels changed, inner none if none did; none
    /// if it can't be told (nothing open, or the GPU didn't say). Waits for the GPU.
    pub fn changed_box(&self, gpu: &Gpu) -> Option<Option<IRect>> {
        let open: Vec<&Transforming> = self.transforming.iter().chain(&self.transform_more).collect();
        if open.is_empty() {
            return None;
        }
        let mut sources = Vec::new();
        for t in open {
            let layer = self.layers.get(&t.layer)?;
            let before = t.before.create_view(&wgpu::TextureViewDescriptor::default());
            sources.push(Ok(gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("changed"),
                layout: &self.pipelines.changed_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&layer.view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&before) },
                ],
            })));
        }
        let boxes = self.boxes(gpu, sources, [&self.pipelines.changed_rows, &self.pipelines.changed_columns]);
        let boxes: Vec<Option<IRect>> = boxes.into_iter().collect::<Result<_, _>>().ok()?;
        Some(boxes.into_iter().flatten().reduce(IRect::union))
    }

    /// The boxes the GPU's passes (`pipelines`: across rows, down columns) find for each of
    /// `sources` (a bind group for them, or a box already known), all drawn and read back
    /// together: none where nothing is marked, an error where the GPU didn't say.
    fn boxes(
        &self,
        gpu: &Gpu,
        sources: Vec<Result<wgpu::BindGroup, Option<IRect>>>,
        [rows_pass, columns_pass]: [&wgpu::RenderPipeline; 2],
    ) -> Vec<Result<Option<IRect>, GpuError>> {
        let (w, h) = (self.width, self.height);
        let (across, down) = (w.div_ceil(BOUNDS_STRETCH).max(1), h.div_ceil(BOUNDS_STRETCH).max(1));
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("bounds") });
        // each source's rows (h x across) and columns (w x down)
        let lines: Vec<_> = sources
            .into_iter()
            .map(|source| {
                source.map(|bind| {
                    [(rows_pass, (h, across)), (columns_pass, (w, down))].map(|(pipeline, size)| {
                        let target = texture(&gpu.device, "bounds", size.0, size.1, LAYER_FORMAT);
                        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
                        let mut pass =
                            render_pass(&mut encoder, "bounds", &view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &bind, &[]);
                        pass.draw(0..3, 0..1);
                        drop(pass);
                        (target, size)
                    })
                })
            })
            .collect();
        gpu.queue.submit([encoder.finish()]);
        // all copied back together, then each read
        let reads: Vec<_> =
            lines.into_iter().map(|l| l.map(|t| t.map(|(t, (a, b))| start_reading(gpu, &t, a, b)))).collect();
        // a line marked if any of its stretches is
        let span = |pixels: &[u8], n: u32| -> Option<(i32, i32)> {
            let n = n as usize;
            let marked =
                |i: usize| pixels.chunks_exact(4 * n).any(|stretch| stretch.get(4 * i).is_some_and(|&v| v > 0));
            let first = (0..n).find(|&i| marked(i))?;
            let last = (0..n).rev().find(|&i| marked(i))?;
            Some((i32::try_from(first).ok()?, i32::try_from(last + 1).ok()?))
        };
        reads
            .into_iter()
            .map(|read| match read {
                Err(known) => Ok(known),
                Ok([rows, columns]) => {
                    let (rows, columns) = (rows.pixels()?, columns.pixels()?);
                    let spans = span(&rows, h).zip(span(&columns, w));
                    Ok(spans.map(|((y0, y1), (x0, x1))| IRect::new(x0, y0, x1, y1)))
                }
            })
            .collect()
    }

    /// Where each row of `layers` together holds pixels with any alpha, as far as the selection
    /// leaves them (`masked`: each pixel's alpha times its coverage, as bytes, rounded to a byte;
    /// see `fs_row_ends`): each row's first such pixel and the one past its last (columns), none
    /// for a row with none. Found on the GPU, which sends back four bytes for each stretch of each
    /// row, not the pixels; none if a layer isn't on the GPU (parked), nothing is selected while
    /// `masked`, or the GPU didn't say. Waits for the GPU.
    pub fn row_ends(&self, gpu: &Gpu, layers: &[LayerId], masked: bool) -> Option<Vec<Option<(u32, u32)>>> {
        let device = &gpu.device;
        let mask = if masked { Some(&self.selection.as_ref()?.view) } else { None };
        let (h, across) = (self.height, self.width.div_ceil(BOUNDS_STRETCH).max(1));
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("row ends") });
        let mut targets = Vec::with_capacity(layers.len());
        for id in layers {
            let layer = self.layers.get(id)?;
            let view =
                |binding, view| wgpu::BindGroupEntry { binding, resource: wgpu::BindingResource::TextureView(view) };
            let (layout, pipeline, entries) = match mask {
                Some(mask) => (
                    &self.pipelines.changed_layout,
                    &self.pipelines.row_ends_masked,
                    vec![view(0, &layer.view), view(1, mask)],
                ),
                None => (&self.pipelines.bounds_layout, &self.pipelines.row_ends, vec![view(0, &layer.view)]),
            };
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("row ends"),
                layout,
                entries: &entries,
            });
            let target = texture(device, "row ends", h, across, LAYER_FORMAT);
            let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass =
                render_pass(&mut encoder, "row ends", &target_view, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
            drop(pass);
            targets.push(target);
        }
        gpu.queue.submit([encoder.finish()]);
        // all copied back together, then each read
        let reads: Vec<Readback> = targets.iter().map(|t| start_reading(gpu, t, h, across)).collect();
        let mut rows: Vec<Option<(u32, u32)>> = vec![None; h as usize];
        for read in reads {
            let pixels = read.pixels().ok()?;
            // target pixel (y, k) holds row y's stretch k
            for (k, line) in (0u32..).zip(pixels.chunks_exact((4 * h as usize).max(1))) {
                for (row, &[f0, f1, l0, l1]) in rows.iter_mut().zip(line.as_chunks::<4>().0) {
                    let (first, last) = (u32::from(f0) | u32::from(f1) << 8, u32::from(l0) | u32::from(l1) << 8);
                    if first == 0 {
                        continue;
                    }
                    let (from, to) = (k * BOUNDS_STRETCH + first - 1, k * BOUNDS_STRETCH + last);
                    *row = Some(row.map_or((from, to), |(a, b)| (a.min(from), b.max(to))));
                }
            }
        }
        Some(rows)
    }

    /// A layer's pixels inside `rect` (on the canvas), rows top to bottom; none if it is off the
    /// canvas. Waits for the GPU.
    pub fn read_layer_part(&self, gpu: &Gpu, id: LayerId, rect: IRect) -> Result<Vec<u8>, GpuError> {
        let rect = rect.intersect(self.full());
        if rect.is_empty() {
            return Ok(Vec::new());
        }
        if rect == self.full() || (self.parked.contains_key(&id) && !self.layers.contains_key(&id)) {
            return self
                .read_layer(gpu, id)
                .map(|p| if rect == self.full() { p } else { cropped(&p, self.width, rect) });
        }
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        start_reading_part(gpu, &layer.texture, rect).pixels()
    }

    /// [`Canvas::read_layer_part`] started: the copy queued, the pixels waited for later (once
    /// whatever guards the canvas is let go).
    pub fn start_reading_layer_part(&self, gpu: &Gpu, id: LayerId, rect: IRect) -> Result<Readback, GpuError> {
        let rect = rect.intersect(self.full());
        if rect.is_empty() {
            return Ok(Readback::Ready(Vec::new()));
        }
        if rect == self.full() {
            return self.start_reading_layer(gpu, id);
        }
        if self.parked.contains_key(&id) && !self.layers.contains_key(&id) {
            return self.read_layer(gpu, id).map(|p| Readback::Ready(cropped(&p, self.width, rect)));
        }
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        Ok(start_reading_part(gpu, &layer.texture, rect))
    }

    /// A layer's pixels (premultiplied RGBA8). Waits for the GPU.
    pub fn read_layer(&self, gpu: &Gpu, id: LayerId) -> Result<Vec<u8>, GpuError> {
        if let Some(parked) = self.parked.get(&id).filter(|_| !self.layers.contains_key(&id)) {
            return parked
                .pixels(self.width, self.height)
                .ok_or_else(|| GpuError::Readback(format!("layer {id:?} parked damaged")));
        }
        let layer = self.layers.get(&id).ok_or_else(|| GpuError::Readback(format!("no layer {id:?}")))?;
        read_texture(gpu, &layer.texture, self.width, self.height)
    }

    /// A bind group of four textures (layer, stroke, clip base, backdrop) plus the grains.
    fn quad(&self, device: &wgpu::Device, views: [&wgpu::TextureView; 4]) -> wgpu::BindGroup {
        let [a, b, c, d] = views;
        self.quad_masked(device, [a, b, c, d], &self.stroke_view, &self.stroke_view)
    }

    /// As [`Self::quad`], with the layer's mask and the mask of the base it is clipped to.
    fn quad_masked(
        &self,
        device: &wgpu::Device,
        views: [&wgpu::TextureView; 4],
        mask: &wgpu::TextureView,
        clip_mask: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let [a, b, c, d] = views;
        quad_bind(
            device,
            &self.pipelines.quad_layout,
            [a, b, c, d, mask, self.second_view(device), clip_mask],
            self.grain_view(),
            &self.grain_sampler,
            &self.paper_view,
        )
    }

    /// The open stroke's second's texture while it has one (else any, unread).
    fn second_view(&self, device: &wgpu::Device) -> &wgpu::TextureView {
        if self.active.is_some_and(|a| a.second.is_some()) {
            self.second_stroke.get(device).1
        } else {
            &self.stroke_view
        }
    }

    /// Layer textures held (the document's and those the history still needs).
    pub fn layer_texture_count(&self) -> usize {
        self.layers.len()
    }

    /// Every texture the canvas holds, each once: its layers, stroke, composite and what that is
    /// made with, its brush images, the undo history's pixels and what any edit under way keeps.
    pub fn textures(&self) -> Vec<wgpu::Texture> {
        let mut all: Vec<&wgpu::Texture> = vec![&self.stroke, &self.composite, &self.shapes, &self.grains, &self.table];
        all.extend(self.layers.values().map(|l| &l.texture));
        all.extend(self.tip_backup.as_ref());
        all.extend(self.fragments.textures());
        all.extend(self.composite_second.made());
        all.extend(self.trace.as_ref().map(|t| &t.texture));
        all.extend(self.scratch.made());
        all.extend(self.second_stroke.made());
        all.extend(self.groups.iter().flat_map(|(pair, _)| pair));
        all.extend(self.clip_group.made().into_iter().chain(self.clip_group_second.made()));
        all.push(self.everything.texture());
        all.extend(self.pencil.as_ref().map(|p| p.view.texture()));
        all.extend(self.liquify.as_ref().map(|l| l.view.texture()));
        all.extend(self.selection.as_ref().map(|s| s.view.texture()));
        all.extend(self.held.as_ref().and_then(Snapshot::texture));
        all.extend(self.smudge.iter().flat_map(Smudge::textures));
        for caches in self.caches.iter().chain(self.remake.as_ref().map(|r| &r.caches)) {
            all.extend(caches.below.textures().chain(caches.above.textures()));
        }
        all.extend(self.undo.iter().chain(&self.redo).flat_map(|s| s.pixels.iter().filter_map(Snapshot::texture)));
        all.extend(self.transforming.iter().chain(&self.transform_more).map(|t| &t.before));
        all.extend(self.backdrop.iter().flat_map(|b| b.views.iter().map(wgpu::TextureView::texture)));
        let mut out: Vec<wgpu::Texture> = Vec::with_capacity(all.len());
        for t in all {
            if !out.contains(t) {
                out.push(t.clone());
            }
        }
        out
    }

    /// What the canvas's textures take, bytes (see [`Canvas::textures`]).
    pub fn texture_bytes(&self) -> u64 {
        textures_bytes(&self.textures())
    }
}

/// What `textures` take on the GPU, bytes: every level and layer of each, as its format packs
/// them (before the driver's own rounding up).
pub fn textures_bytes(textures: &[wgpu::Texture]) -> u64 {
    textures
        .iter()
        .map(|t| {
            let (bw, bh) = t.format().block_dimensions();
            let block = u64::from(t.format().block_copy_size(None).unwrap_or(4));
            let layers = u64::from(t.depth_or_array_layers()) * u64::from(t.sample_count());
            (0..t.mip_level_count())
                .map(|level| {
                    let (w, h) = ((t.width() >> level).max(1), (t.height() >> level).max(1));
                    u64::from(w.div_ceil(bw)) * u64::from(h.div_ceil(bh)) * block * layers
                })
                .sum::<u64>()
        })
        .sum()
}

impl Pipelines {
    pub(crate) fn new(device: &wgpu::Device, abilities: Abilities, cache: Option<wgpu::PipelineCache>) -> Pipelines {
        let kept = cache.as_ref();
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let array_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT.union(wgpu::ShaderStages::COMPUTE),
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        };
        let sampler_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT.union(wgpu::ShaderStages::COMPUTE),
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let quad_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("layer, stroke, clip, backdrop, grains"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                tex_entry(3),
                array_entry(4),
                sampler_entry(5),
                tex_entry(6),
                tex_entry(7),
                tex_entry(8),
                // the paper's tile, filtered (with the grains' sampler)
                wgpu::BindGroupLayoutEntry {
                    binding: 9,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let brush_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shapes, grains and the selection"),
            entries: &[
                array_entry(0),
                array_entry(1),
                sampler_entry(2),
                sampler_entry(3),
                // the selection, filtered where the stamp samples it (and where a smudge moves paint)
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT.union(wgpu::ShaderStages::COMPUTE),
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let sampled_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sampled"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("uniforms"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: NonZeroU64::new(UNIFORM_SIZE),
                },
                count: None,
            }],
        });
        let module = |label, src: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let stamp_module =
            module("stamp", concat!(include_str!("shaders/blend.wgsl"), include_str!("shaders/stamp.wgsl")));
        let composite_module =
            module("composite", concat!(include_str!("shaders/blend.wgsl"), include_str!("shaders/composite.wgsl")));
        let display_module = module("display", include_str!("shaders/display.wgsl"));
        let surround_module = module("surround", include_str!("shaders/surround.wgsl"));
        let surround_picture_module = module("surround picture", include_str!("shaders/surround_picture.wgsl"));
        let backdrop_module = module("backdrop", include_str!("shaders/backdrop.wgsl"));
        let transform_module = module("transform", include_str!("shaders/transform.wgsl"));
        let selection_module = module("selection", include_str!("shaders/selection.wgsl"));
        let layout = |label, groups: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: groups,
                immediate_size: 0,
            })
        };
        let stamp_layout = layout("stamp", &[Some(&uniform_layout), Some(&brush_layout)]);
        let composite_layout = layout("composite", &[Some(&quad_layout), Some(&uniform_layout)]);
        let display_pipeline_layout = layout("display", &[Some(&sampled_layout), Some(&uniform_layout)]);
        let lut_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("colour table"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D3,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let display_lut_layout =
            layout("display with a table", &[Some(&sampled_layout), Some(&uniform_layout), Some(&lut_layout)]);
        let veil_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("veil"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                // (the vertices read which cells to draw)
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(size_of::<VeilUniform>() as u64),
                },
                count: None,
            }],
        });
        let veil_pipeline_layout =
            layout("veil", &[Some(&sampled_layout), Some(&uniform_layout), Some(&lut_layout), Some(&veil_layout)]);
        // a transform's copy, its sampler and the selection
        let transform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("transform source"),
            entries: &[
                // filtered where an adjustment samples it
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                sampler_entry(1),
                tex_entry(2),
            ],
        });
        let transform_pipeline_layout = layout("transform", &[Some(&transform_layout), Some(&uniform_layout)]);
        let before_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("adjustment copy"),
            entries: &[tex_entry(0), tex_entry(1)],
        });
        let filter_pipeline_layout =
            layout("adjustment", &[Some(&transform_layout), Some(&uniform_layout), Some(&before_layout)]);
        let bounds_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bounds"),
            entries: &[tex_entry(0)],
        });
        let bounds_module = module("bounds", include_str!("shaders/bounds.wgsl"));
        let changed_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("changed"),
            entries: &[tex_entry(0), tex_entry(1)],
        });
        let bounds_pipeline = |group: &wgpu::BindGroupLayout, fs| {
            let pipeline_layout = layout("bounds", &[Some(group)]);
            blended_pipeline(device, kept, &pipeline_layout, &bounds_module, fs, ("vs_full", fs), LAYER_FORMAT, None)
        };
        let (bounds_rows, bounds_columns) =
            (bounds_pipeline(&bounds_layout, "fs_rows"), bounds_pipeline(&bounds_layout, "fs_columns"));
        let (changed_rows, changed_columns) = (
            bounds_pipeline(&changed_layout, "fs_changed_rows"),
            bounds_pipeline(&changed_layout, "fs_changed_columns"),
        );
        let (row_ends, row_ends_masked) =
            (bounds_pipeline(&bounds_layout, "fs_row_ends"), bounds_pipeline(&changed_layout, "fs_row_ends_masked"));
        let flip_module = module("flip", include_str!("shaders/flip.wgsl"));
        let flip_layout = layout("flip", &[Some(&bounds_layout)]);
        let flip_pipeline =
            |fs| blended_pipeline(device, kept, &flip_layout, &flip_module, fs, ("vs_full", fs), LAYER_FORMAT, None);
        let (flip_across, flip_down) = (flip_pipeline("fs_across"), flip_pipeline("fs_down"));
        let invert = flip_pipeline("fs_invert");
        let crop_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("crop"),
            entries: &[
                tex_entry(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let crop_module = module("crop", include_str!("shaders/crop.wgsl"));
        let crop = blended_pipeline(
            device,
            kept,
            &layout("crop", &[Some(&crop_layout)]),
            &crop_module,
            "crop",
            ("vs_full", "fs_crop"),
            LAYER_FORMAT,
            None,
        );
        let filter_module = module("filter", include_str!("shaders/filter.wgsl"));
        let filters = FILTER_PASSES
            .iter()
            .map(|&fs| {
                let pipeline = blended_pipeline(
                    device,
                    kept,
                    &filter_pipeline_layout,
                    &filter_module,
                    fs,
                    ("vs_filter", fs),
                    LAYER_FORMAT,
                    None,
                );
                (fs, pipeline)
            })
            .collect();
        let liquify = abilities.liquify_format.map(|format| {
            let liquify_module = module("liquify", include_str!("shaders/liquify.wgsl"));
            let stamp = blended_pipeline(
                device,
                kept,
                &layout("liquify stamps", &[Some(&uniform_layout)]),
                &liquify_module,
                "liquify stamps",
                ("vs_stamp", "fs_stamp"),
                LIQUIFY_SUMS_FORMAT,
                Some(ADD),
            );
            let liquify_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("liquify step"),
                entries: &[tex_entry(0), tex_entry(1), tex_entry(2)],
            });
            let step = blended_pipeline(
                device,
                kept,
                &layout("liquify step", &[Some(&uniform_layout), Some(&liquify_layout)]),
                &liquify_module,
                "liquify step",
                ("vs_step", "fs_step"),
                format,
                None,
            );
            LiquifyPipelines { stamp, step, format, layout: liquify_layout }
        });
        let surround_pipeline_layout = layout("surround", &[Some(&uniform_layout)]);
        // the compute passes, where the GPU runs them (none where it has no storage buffers)
        let compute = abilities.computes.then(|| {
            let storage = |binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            };
            let compute_texture = |binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            };
            let smudge_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("smudge"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: true,
                            min_binding_size: NonZeroU64::new(SMUDGE_UNIFORM_SIZE),
                        },
                        count: None,
                    },
                    storage(1),
                    storage(2),
                    storage(3),
                    storage(4),
                    // a pass of wet paint's stamps
                    wgpu::BindGroupLayoutEntry {
                        binding: 5,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: true,
                            min_binding_size: NonZeroU64::new(WET_PASS_SIZE),
                        },
                        count: None,
                    },
                    // a dual brush's second, and the layer as it was (its paint laid in place)
                    compute_texture(6),
                    compute_texture(7),
                    // the layer as a smudge's last pass left it
                    compute_texture(8),
                    // the image as last shown (a smudge picking up from every layer)
                    compute_texture(9),
                ],
            });
            let smudge_module = module(
                "smudge",
                concat!(
                    include_str!("shaders/blend.wgsl"),
                    include_str!("shaders/smudge.wgsl"),
                    include_str!("shaders/smudge_compute.wgsl")
                ),
            );
            let smudge_pipeline_layout = layout("smudge", &[Some(&smudge_layout), Some(&brush_layout)]);
            let smudge_pass = |label, entry| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(label),
                    layout: Some(&smudge_pipeline_layout),
                    module: &smudge_module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: kept,
                })
            };
            let smudge_carry = smudge_pass("smudge carry", "cs_carry");
            let smudge_dull = smudge_pass("smudge dull", "cs_dull");
            let smudge_blur_down = smudge_pass("smudge blur down", "cs_blur_down");
            let smudge_blur_across = smudge_pass("smudge blur across", "cs_blur_across");
            let smudge_deposit = smudge_pass("smudge deposit", "cs_deposit");
            let smudge_deposit_run = smudge_pass("smudge deposit run", "cs_deposit_run");
            let smudge_synthesize = smudge_pass("smudge synthesize", "cs_synthesize");
            let smudge_wet_plots = smudge_pass("smudge wet plots", "cs_wet_plots");
            // stamps laid by their stroke's rule: the stamp's uniform, the frame's stamps, the part's
            // tiles, the stroke as it stands and where the part goes
            let read_storage = |binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            };
            let rule_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("stamp rule"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: true,
                            min_binding_size: NonZeroU64::new(UNIFORM_SIZE),
                        },
                        count: None,
                    },
                    read_storage(1),
                    read_storage(2),
                    compute_texture(3),
                    storage(4),
                ],
            });
            let rule_module = module(
                "stamp rule",
                concat!(
                    include_str!("shaders/blend.wgsl"),
                    include_str!("shaders/stamp.wgsl"),
                    include_str!("shaders/stamp_rule.wgsl"),
                    include_str!("shaders/stamp_rule_compute.wgsl")
                ),
            );
            let stamp_rule = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("stamp rule"),
                layout: Some(&layout("stamp rule", &[Some(&rule_layout), Some(&brush_layout)])),
                module: &rule_module,
                entry_point: Some("cs_stamp_rule"),
                compilation_options: Default::default(),
                cache: kept,
            });
            ComputePipelines {
                stamp_rule,
                rule_layout,
                smudge_layout,
                smudge_carry,
                smudge_dull,
                smudge_blur_down,
                smudge_blur_across,
                smudge_deposit,
                smudge_deposit_run,
                smudge_synthesize,
                smudge_wet_plots,
            }
        });

        // in place of the compute passes or half floats where the GPU lacks either
        let fragments = (compute.is_none() || liquify.is_none()).then(|| {
            let liquify_with = liquify.is_none().then_some((&uniform_layout, &transform_layout, &filter_module));
            fragments::FragmentPipelines::new(device, kept, &brush_layout, abilities.stroke_format, liquify_with)
        });
        let overlay_module = module("overlay", include_str!("shaders/overlay.wgsl"));
        let stamp_pipeline = |label, blend| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&stamp_layout),
                vertex: wgpu::VertexState {
                    module: &stamp_module,
                    entry_point: Some("vs_stamp"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<StampInstance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &STAMP_ATTRIBUTES,
                    })],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &stamp_module,
                    entry_point: Some("fs_stamp"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: abilities.stroke_format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: kept,
            })
        };
        let stamp = stamp_pipeline("stamp", PREMULTIPLIED_OVER);
        let stamp_max = stamp_pipeline("stamp max", MAXIMUM);
        let full = |label, entry, blend| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&composite_layout),
                vertex: wgpu::VertexState {
                    module: &composite_module,
                    entry_point: Some("vs_full"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &composite_module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: LAYER_FORMAT,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: kept,
            })
        };
        Pipelines {
            layer: full("layer", "fs_layer", Some(PREMULTIPLIED_OVER)),
            layer_atop: full("layer atop", "fs_layer", Some(ATOP)),
            blend: full("blend", "fs_blend", None),
            solid: full("solid", "fs_solid", None),
            commit_paint: full("commit paint", "fs_commit", Some(PREMULTIPLIED_OVER)),
            commit_erase: full("commit erase", "fs_commit", Some(DESTINATION_OUT)),
            commit_locked: full("commit locked", "fs_commit_locked", None),
            transform: blended_pipeline(
                device,
                kept,
                &transform_pipeline_layout,
                &transform_module,
                "transform",
                ("vs_transform", "fs_transform"),
                LAYER_FORMAT,
                Some(PREMULTIPLIED_OVER),
            ),
            transform_static: sampled_pipeline(
                device,
                kept,
                &transform_pipeline_layout,
                &transform_module,
                "transform static",
                "vs_transform",
                "fs_static",
                LAYER_FORMAT,
            ),
            transform_layout,
            bounds_layout,
            bounds_rows,
            bounds_columns,
            changed_layout,
            changed_rows,
            changed_columns,
            row_ends,
            row_ends_masked,
            flip_across,
            flip_down,
            invert,
            crop_layout,
            crop,
            before_layout,
            filters,
            filter_layout: filter_pipeline_layout,
            liquify,
            mesh: device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("warp"),
                layout: Some(&transform_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &transform_module,
                    entry_point: Some("vs_mesh"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<[f32; 4]>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &MESH_ATTRIBUTES,
                    })],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &transform_module,
                    entry_point: Some("fs_mesh"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: LAYER_FORMAT,
                        blend: Some(PREMULTIPLIED_OVER),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: kept,
            }),
            thumb: sampled_pipeline(
                device,
                kept,
                &display_pipeline_layout,
                &display_module,
                "thumbnail",
                "vs_thumb",
                "fs_thumb",
                LAYER_FORMAT,
            ),
            stamp,
            stamp_max,
            stroke_format: abilities.stroke_format,
            fragments,
            compute,
            lut_layout,
            display_lut_layout,
            quad_layout,
            brush_layout,
            sampled_layout,
            uniform_layout,
            display_module,
            display_pipeline_layout,

            surround_module,
            surround_pipeline_layout,
            surround_picture_module,

            stamp_layout,
            overlay_module,

            selection_module,

            backdrop_module,
            veil_layout,
            veil_pipeline_layout,
            cache,
            store: OnceLock::new(),
        }
    }
}

/// The adjustment passes, by their fragment entry in `filter.wgsl`.
/// A copy of `rect` of the layer-format texture `source`, for an undo step.
fn region_copy(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    source: &wgpu::Texture,
    rect: IRect,
) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("undo"),
        size: extent(rect.width(), rect.height()),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: LAYER_FORMAT,
        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    encoder.copy_texture_to_texture(
        copy_at(source, rect.x0, rect.y0),
        copy_at(&texture, 0, 0),
        extent(rect.width(), rect.height()),
    );
    texture
}

/// The part of liquify's field (`width` by `height`, `scale` field pixels a canvas pixel) a step of
/// `stamps` reaches, field pixels from the top left to the bottom right: all of it for none.
fn liquify_reach(stamps: &[LiquifyStamp], (width, height): (u32, u32), [across, down]: [f32; 2]) -> [u32; 4] {
    if stamps.is_empty() {
        return [0, 0, width, height];
    }
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for st in stamps {
        let ([x, y], r) = (st.centre, st.radius.max(LIQUIFY_LEAST_RADIUS));
        left = left.min(x - r);
        top = top.min(y - r);
        right = right.max(x + r);
        bottom = bottom.max(y + r);
    }
    let low = |v: f32, most: u32| (v.floor() as i64 - 1).clamp(0, i64::from(most)) as u32;
    let high = |v: f32, most: u32| (v.ceil() as i64 + 1).clamp(0, i64::from(most)) as u32;
    [low(left * across, width), low(top * down, height), high(right * across, width), high(bottom * down, height)]
}

/// The smallest a liquify stamp can be, canvas pixels.
const LIQUIFY_LEAST_RADIUS: f32 = 0.25;

/// What a liquify step's stamps add up to: an offset, and how much is rebuilt.
const LIQUIFY_SUMS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// The liquify field: two floats of offset a pixel, as many bits as can be drawn into here. Each
/// step redraws the field from itself, so half floats would drift.
pub(crate) fn liquify_format(adapter: &wgpu::Adapter) -> wgpu::TextureFormat {
    let wanted = wgpu::TextureFormat::Rg32Float;
    let needed = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT;
    let can = adapter.get_texture_format_features(wanted).allowed_usages.contains(needed);
    if can { wanted } else { wgpu::TextureFormat::Rg16Float }
}

/// Added to what is there (liquify stamps into the field).
const ADD: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

const FILTER_PASSES: [&str; 17] = [
    "fs_glitch",
    "fs_clone",
    "fs_liquified",
    "fs_hsb",
    "fs_down",
    "fs_blur",
    "fs_up",
    "fs_sharpen",
    "fs_noise",
    "fs_streak",
    "fs_zoom",
    "fs_chroma",
    "fs_halftone",
    "fs_bloom",
    "fs_curves",
    "fs_gradient",
    "fs_balance",
];

/// A full-screen pipeline (no vertex buffers) with its blending.
fn blended_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    label: &str,
    (vs, fs): (&str, &str),
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vs),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fs),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache,
    })
}

fn sampled_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    label: &str,
    vs: &str,
    fs: &str,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    blended_pipeline(device, cache, layout, module, label, (vs, fs), format, None)
}

/// One frame's uniforms, a slot per draw.
#[derive(Default)]
struct UniformData {
    data: Vec<u8>,
}

impl UniformData {
    /// Adds `value` in the next slot (as many as it fills) and returns its dynamic offset.
    fn push<T: bytemuck::Pod>(&mut self, value: &T) -> u32 {
        let offset = self.data.len();
        self.data.extend_from_slice(bytemuck::bytes_of(value));
        let slots = (size_of::<T>() as u64).div_ceil(SLOT).max(1);
        self.data.resize(offset + (slots * SLOT) as usize, 0);
        u32::try_from(offset).unwrap_or(0)
    }
}

/// `ops` without the tips taken off again among them: what a tip covered comes back as it was, so
/// one that never reached the screen is work for nothing. Behind with a fast stroke, a frame has
/// a tip for every input event since the last, and drawing them all left it further behind.
fn without_passing_tips(ops: Vec<Op>) -> Vec<Op> {
    let mut kept: Vec<Op> = Vec::with_capacity(ops.len());
    for op in ops {
        if let Op::Untip(rect) = op
            && let [.., Op::SaveTip(saved), Op::Stamps { .. }] = kept.as_slice()
            && *saved == rect
        {
            kept.truncate(kept.len() - 2);
            continue;
        }
        kept.push(op);
    }
    kept
}

/// Whether `ops` lay a stroke again from scratch (a layer's, not an adjustment's mask) and then end
/// it: its end redrawn whole.
fn lays_ended_stroke_again(ops: &[Op]) -> bool {
    let from = ops.iter().position(|op| matches!(op, Op::Stamps { clear: true, pencil: false, .. }));
    from.is_some_and(|from| ops.iter().skip(from).any(|op| matches!(op, Op::Commit(_))))
}

/// `stamps` laid after those `laid` holds, as far as it keeps them (see [`LAID_KEPT_MOST`]).
fn keep_laid(laid: &mut Option<Vec<Stamp>>, stamps: &[Stamp]) {
    if let Some(kept) = laid.as_mut() {
        if kept.len() + stamps.len() <= LAID_KEPT_MOST {
            kept.extend_from_slice(stamps);
        } else {
            *laid = None;
        }
    }
}

/// How many of `stamps` (a stroke's final form) were laid already: those `laid` holds, if they are
/// all still at its start (and laying it whole isn't asked for, `whole`).
fn laid_before(laid: Option<&[Stamp]>, stamps: &[Stamp], whole: bool) -> Option<usize> {
    laid.filter(|laid| !whole && !laid.is_empty() && stamps.starts_with(laid)).map(<[Stamp]>::len)
}

/// `ops` without the open stroke's stamps into `layer` at their end (not its second's, nor an
/// adjustment's mask's), nor the tips put aside and given back among them, back to the last other
/// work: the stroke redrawn from scratch after them clears what they would lay.
fn drop_superseded_stamps(ops: &mut Vec<Op>, layer: LayerId) {
    while let Some(op) = ops.last() {
        let superseded = match op {
            Op::Stamps { second: false, pencil: false, layer: on, .. } => *on == layer,
            Op::SaveTip(_) | Op::Untip(_) => true,
            _ => false,
        };
        if !superseded {
            break;
        }
        ops.pop();
    }
}

/// The most work of a stroke laid again the next render that shows the canvas lays, the last such
/// render's `work` having gone on on the GPU `after` ms past being sent (see [`RELAY_GPU_MS`]).
fn relay_budget(work: u64, after: f64) -> u64 {
    if after > RELAY_GPU_MS * RELAY_BEHIND {
        ((work as f64 * RELAY_GPU_MS / after) as u64).max(RELAY_LEAST)
    } else {
        u64::MAX
    }
}

/// The work of `stamps` on a canvas `full` (see [`stamp_work`]).
fn stamps_work(stamps: &[StampInstance], full: IRect, in_place: bool) -> u64 {
    stamps.iter().fold(0, |work, s| work.saturating_add(stamp_work(s, full, in_place)))
}

/// `ops` with stamps of more work than `most` (the first for paint laid in place, the second for
/// the rest), or more than `most_stamps` of them, as several in a row of no more (a stamp is never
/// cut in two): a stroke redrawn whole would otherwise reach the GPU as one piece.
fn in_pieces(ops: Vec<Op>, full: IRect, (in_place_most, most): (u64, u64), most_stamps: u64) -> Vec<Op> {
    let mut pieces = Vec::with_capacity(ops.len());
    for op in ops {
        let Op::Stamps { second, instances, wet, picks, times, style, clear, layer, pencil } = op else {
            pieces.push(op);
            continue;
        };
        let in_place = style.in_place() && !second;
        let most = if in_place { in_place_most } else { most };
        // how many stamps go in each
        let mut counts = Vec::new();
        let (mut count, mut work) = (0usize, 0u64);
        for s in &instances {
            let more = stamp_work(s, full, in_place);
            if count > 0 && (work.saturating_add(more) > most || count as u64 >= most_stamps) {
                counts.push(count);
                (count, work) = (0, 0);
            }
            count += 1;
            work = work.saturating_add(more);
        }
        if counts.is_empty() {
            pieces.push(Op::Stamps { second, instances, wet, picks, times, style, clear, layer, pencil });
            continue;
        }
        counts.push(count);
        let (mut instances, mut wet, mut times) = (instances.into_iter(), wet.into_iter(), times.into_iter());
        let mut picks = picks.into_iter();
        for (i, count) in counts.into_iter().enumerate() {
            pieces.push(Op::Stamps {
                second,
                instances: instances.by_ref().take(count).collect(),
                wet: wet.by_ref().take(count).collect(),
                picks: picks.by_ref().take(count).collect(),
                times: times.by_ref().take(count).collect(),
                style,
                // from scratch the first time only
                clear: clear && i == 0,
                layer,
                pencil,
            });
        }
    }
    pieces
}

/// The rows of `rect` (on the picture) out of a picture `width` pixels wide (RGBA8).
fn cropped(pixels: &[u8], width: u32, rect: IRect) -> Vec<u8> {
    let (row, x0, x1) = (width as usize * 4, rect.x0.max(0) as usize * 4, rect.x1.max(0) as usize * 4);
    let mut out = Vec::with_capacity(rect.width() as usize * rect.height() as usize * 4);
    for line in pixels.chunks_exact(row.max(1)).skip(rect.y0.max(0) as usize).take(rect.height() as usize) {
        out.extend_from_slice(line.get(x0..x1).unwrap_or_default());
    }
    out
}

/// A buffer holding `contents`, made as wgpu's `create_buffer_init` makes one but never panicking:
/// where the device can't make it (past its limits or its memory, or the device lost: that one
/// panicked then), it comes back holding nothing, said in the log, and what uses it fails as the
/// GPU's errors do (said, not fatal).
pub(crate) fn buffer_init(
    device: &wgpu::Device,
    label: &str,
    contents: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    let size = (contents.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT).max(wgpu::COPY_BUFFER_ALIGNMENT);
    #[cfg(test)]
    let size = if tests::fails(label) { device.limits().max_buffer_size.saturating_add(4) } else { size };
    let buffer =
        device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: true });
    match buffer.get_mapped_range_mut(..) {
        // (its size is at least as many bytes)
        Ok(mut view) => view.slice(..contents.len()).copy_from_slice(contents),
        Err(e) => log::error!("the buffer {label} couldn't be made: {e}"),
    }
    buffer.unmap();
    buffer
}

fn texture(device: &wgpu::Device, label: &str, width: u32, height: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
    // where the GPU's block compression loses parts of a picture redrawn a part at a time (Mali),
    // a texture that can be a storage one is kept uncompressed
    let uncompressed = crate::textures_uncompressed() && format == wgpu::TextureFormat::Rgba8Unorm;
    #[cfg(test)]
    let width = if tests::fails(label) { device.limits().max_texture_dimension_2d + 1 } else { width };
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: extent(width, height),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | if uncompressed { wgpu::TextureUsages::STORAGE_BINDING } else { wgpu::TextureUsages::empty() },
        view_formats: &[],
    })
}

/// A pair of textures layers are composited onto, the result in one of them.
/// The smallest box [x0, y0, x1, y1) around a thumbnail's pixels with any alpha.
fn alpha_bounds(t: &Thumbnail) -> Option<[u32; 4]> {
    painted_bounds(t, |[_, _, _, alpha]| alpha > 0)
}

/// Where a mask's thumbnail is painted on: what isn't white.
fn ink_bounds(t: &Thumbnail) -> Option<[u32; 4]> {
    painted_bounds(t, |[r, ..]| r < 255)
}

/// The pixels of a thumbnail that `painted` holds for, as [x0, y0, x1, y1); none if none.
fn painted_bounds(t: &Thumbnail, painted: impl Fn([u8; 4]) -> bool) -> Option<[u32; 4]> {
    painted_bounds_of(&t.rgba, t.width, painted)
}

/// [`painted_bounds`] of pixels `width` wide, a row at a time: a row's first and last painted
/// pixels only widen the box.
fn painted_bounds_of(rgba: &[u8], width: u32, painted: impl Fn([u8; 4]) -> bool) -> Option<[u32; 4]> {
    let mut b: Option<[u32; 4]> = None;
    for (y, row) in rgba.chunks_exact(width.max(1) as usize * 4).enumerate() {
        let pixels = row.as_chunks::<4>().0;
        let Some(first) = pixels.iter().position(|p| painted(*p)) else { continue };
        let last = pixels.iter().rposition(|p| painted(*p)).unwrap_or(first);
        let (x0, x1, y) = (first as u32, last as u32 + 1, y as u32);
        b = Some(match b {
            Some([bx0, by0, bx1, _]) => [bx0.min(x0), by0, bx1.max(x1), y + 1],
            None => [x0, y, x1, y + 1],
        });
    }
    b
}

/// The old [`painted_bounds`], a pixel at a time: what [`painted_bounds_of`] must still give.
#[cfg(test)]
fn painted_bounds_slowly(t: &Thumbnail, painted: impl Fn([u8; 4]) -> bool) -> Option<[u32; 4]> {
    let mut b: Option<[u32; 4]> = None;
    for (i, px) in t.rgba.as_chunks::<4>().0.iter().enumerate() {
        if painted(*px) {
            let (x, y) = ((i as u32) % t.width.max(1), (i as u32) / t.width.max(1));
            b = Some(match b {
                Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1)],
                None => [x, y, x + 1, y + 1],
            });
        }
    }
    b
}

/// The longest side of a parked layer's small pictures, pixels: as big as any thumbnail asked for.
const PARKED_PICTURE_SIDE: u32 = 192;

/// How a remake of the caches went: over how many renders, and the most items one part took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemakeStats {
    pub renders: u32,
    pub largest_part: usize,
}

/// A layer's pixels made ready to park: compressed, with its small pictures. Made on any thread
/// (the slow part of [`Canvas::park_pixels`]), then given to [`Canvas::park_ready`].
pub struct ReadyToPark {
    parked: Parked,
    pictures: Pictures,
}

impl ReadyToPark {
    /// Of a layer's pixels (premultiplied RGBA, `width` x `height`).
    pub fn of(rgba: &[u8], width: u32, height: u32) -> ReadyToPark {
        let pictures = Pictures::of(rgba, width, height);
        ReadyToPark { parked: Parked::of(rgba, width, pictures.bounds), pictures }
    }

    /// How many bytes the compressed pixels take.
    pub fn bytes(&self) -> usize {
        self.parked.lz4.len()
    }
}

/// A parked layer's pixels: the rectangle painted (none if nothing), its rows compressed, so a
/// layer drawn on in one place costs little to keep and to bring back. The rows are shared, so a
/// read of the layer takes them as they are and decodes them once whatever guards the canvas is
/// let go (see [`Readback::Packed`]).
#[derive(Clone)]
struct Parked {
    rect: Option<IRect>,
    lz4: Arc<[u8]>,
}

impl Parked {
    /// Of a layer's pixels (premultiplied RGBA, `width` wide), painted only within `rect`.
    fn of(rgba: &[u8], width: u32, rect: Option<IRect>) -> Parked {
        let rect = rect.filter(|r| !r.is_empty());
        let mut rows = Vec::new();
        if let Some(r) = rect {
            let row = r.width() as usize * 4;
            rows.reserve(row * r.height() as usize);
            for y in r.y0..r.y1 {
                let start = (y as usize * width as usize + r.x0 as usize) * 4;
                rows.extend_from_slice(rgba.get(start..start + row).unwrap_or_default());
            }
        }
        Parked { rect, lz4: Arc::from(procraft_engine::applz4::encode(&rows)) }
    }

    /// The painted rectangle's rows, one after another; none if damaged.
    fn rows(&self) -> Option<Vec<u8>> {
        let size = self.rect.map_or(0, |r| r.width() as usize * r.height() as usize * 4);
        procraft_engine::applz4::decode(&self.lz4, size).filter(|p| p.len() == size)
    }

    /// The whole layer (`width` x `height`, clear outside the rectangle); none if damaged.
    fn pixels(&self, width: u32, height: u32) -> Option<Vec<u8>> {
        let rows = self.rows()?;
        let mut full = vec![0u8; width as usize * height as usize * 4];
        if let Some(r) = self.rect {
            let row = r.width() as usize * 4;
            for (y, src) in (r.y0..r.y1).zip(rows.chunks_exact(row.max(1))) {
                let start = (y as usize * width as usize + r.x0 as usize) * 4;
                full.get_mut(start..start + row)?.copy_from_slice(src);
            }
        }
        Some(full)
    }
}

/// A parked layer's small pictures: the whole layer, and what is drawn on it (none if nothing);
/// and where it is drawn (none if nowhere).
struct Pictures {
    whole: Thumbnail,
    drawn: Option<Thumbnail>,
    bounds: Option<IRect>,
}

impl Pictures {
    /// Of a layer's pixels (premultiplied RGBA, `width` x `height`).
    fn of(rgba: &[u8], width: u32, height: u32) -> Pictures {
        // read where they are, the layer neither copied nor cut out first (a large one is many
        // megabytes, and an undo brings one back and parks another)
        let whole = shrink_part(rgba, width, [0, 0, width, height], PARKED_PICTURE_SIDE);
        let painted = painted_bounds_of(rgba, width, |[_, _, _, alpha]| alpha > 0);
        let drawn = painted.map(|b| shrink_part(rgba, width, b, PARKED_PICTURE_SIDE));
        let bounds =
            painted.map(|[x0, y0, x1, y1]| IRect { x0: x0 as i32, y0: y0 as i32, x1: x1 as i32, y1: y1 as i32 });
        Pictures { whole, drawn, bounds }
    }
}

/// A picture box-filtered to fit `side` pixels (never enlarged).
fn shrink(t: &Thumbnail, side: u32) -> Thumbnail {
    shrink_part(&t.rgba, t.width, [0, 0, t.width, t.height], side)
}

/// Part [x0, y0, x1, y1) of a picture `width` wide (its rows in `rgba`), box-filtered to fit `side`
/// pixels (never enlarged): each pixel the rounded mean of those that fall in it, as [`shrink`]
/// was before, but which column each source column goes to worked out once, the counts by row
/// and column, and clear pixels (nothing to add) passed over.
fn shrink_part(rgba: &[u8], width: u32, [x0, y0, x1, y1]: [u32; 4], side: u32) -> Thumbnail {
    let (pw, ph) = ((x1.saturating_sub(x0)).max(1), (y1.saturating_sub(y0)).max(1));
    let scale = (side.max(1) as f32 / pw.max(ph) as f32).min(1.0);
    let w = ((pw as f32 * scale).round() as u32).clamp(1, pw);
    let h = ((ph as f32 * scale).round() as u32).clamp(1, ph);
    let stride = width as usize * 4;
    let row_of = |y: u32| {
        let start = (y0 + y) as usize * stride + x0 as usize * 4;
        rgba.get(start..start + pw as usize * 4).unwrap_or_default()
    };
    if (w, h) == (pw, ph) {
        let mut out = Vec::with_capacity(pw as usize * ph as usize * 4);
        for y in 0..ph {
            out.extend_from_slice(row_of(y));
        }
        return Thumbnail { width: pw, height: ph, rgba: out };
    }
    let columns: Vec<usize> = (0..pw).map(|x| (u64::from(x) * u64::from(w) / u64::from(pw)) as usize).collect();
    let mut per_column = vec![0u32; w as usize];
    for &c in &columns {
        if let Some(n) = per_column.get_mut(c) {
            *n += 1;
        }
    }
    let mut per_row = vec![0u32; h as usize];
    let mut sums = vec![0u32; w as usize * h as usize * 4];
    let line = w as usize * 4;
    for y in 0..ph {
        let ty = (u64::from(y) * u64::from(h) / u64::from(ph)) as usize;
        if let Some(n) = per_row.get_mut(ty) {
            *n += 1;
        }
        let Some(out) = sums.get_mut(ty * line..(ty + 1) * line) else { continue };
        for (px, &tx) in row_of(y).as_chunks::<4>().0.iter().zip(&columns) {
            if u32::from_ne_bytes(*px) == 0 {
                continue;
            }
            if let Some(sum) = out.get_mut(tx * 4..tx * 4 + 4) {
                for (s, v) in sum.iter_mut().zip(px) {
                    *s += u32::from(*v);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for (row, rn) in sums.chunks(line).zip(&per_row) {
        for (sum, cn) in row.as_chunks::<4>().0.iter().zip(&per_column) {
            let n = (rn * cn).max(1);
            out.extend(sum.iter().map(|v| ((v + n / 2) / n) as u8));
        }
    }
    Thumbnail { width: w, height: h, rgba: out }
}

/// The old [`shrink`], a pixel at a time: what [`shrink_part`] must still give.
#[cfg(test)]
fn shrink_slowly(t: &Thumbnail, side: u32) -> Thumbnail {
    let (width, height) = (t.width.max(1), t.height.max(1));
    let scale = (side.max(1) as f32 / width.max(height) as f32).min(1.0);
    let w = ((width as f32 * scale).round() as u32).clamp(1, width);
    let h = ((height as f32 * scale).round() as u32).clamp(1, height);
    if (w, h) == (width, height) {
        return Thumbnail { width, height, rgba: t.rgba.clone() };
    }
    let mut sums = vec![0u32; w as usize * h as usize * 4];
    let mut counts = vec![0u32; w as usize * h as usize];
    for (y, row) in t.rgba.chunks_exact(width as usize * 4).enumerate() {
        let ty = (y as u64 * u64::from(h) / u64::from(height)) as usize;
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            let tx = (x as u64 * u64::from(w) / u64::from(width)) as usize;
            let i = ty * w as usize + tx;
            if let Some(c) = counts.get_mut(i) {
                *c += 1;
            }
            for (k, v) in px.iter().enumerate() {
                if let Some(sum) = sums.get_mut(i * 4 + k) {
                    *sum += u32::from(*v);
                }
            }
        }
    }
    let rgba = sums
        .as_chunks::<4>()
        .0
        .iter()
        .zip(&counts)
        .flat_map(|(sum, n)| sum.iter().map(move |v| ((v + n / 2) / (*n).max(1)) as u8).collect::<Vec<_>>())
        .collect();
    Thumbnail { width: w, height: h, rgba }
}

/// Part [x0, y0, x1, y1) of a thumbnail.
fn crop(t: &Thumbnail, [x0, y0, x1, y1]: [u32; 4]) -> Thumbnail {
    let row = t.width as usize * 4;
    let mut rgba = Vec::with_capacity((x1 - x0) as usize * (y1 - y0) as usize * 4);
    for y in y0..y1 {
        let start = y as usize * row + x0 as usize * 4;
        rgba.extend_from_slice(t.rgba.get(start..start + (x1 - x0) as usize * 4).unwrap_or_default());
    }
    Thumbnail { width: x1 - x0, height: y1 - y0, rgba }
}

/// A pair of textures layers are composited onto, the result in one of them: the first, and
/// the second that blend modes other than Normal draw into.
struct Stack<'a> {
    first: (&'a wgpu::Texture, &'a wgpu::TextureView),
    second: Second<'a>,
}

enum Second<'a> {
    Made(&'a wgpu::Texture, &'a wgpu::TextureView),
    /// Made the first time a blend needs it.
    OnDemand(&'a OnDemand, &'a wgpu::Device),
}

/// A texture made the first time it is wanted, and kept from then on: one most canvases never
/// want (a ping-pong partner, a scratch copy).
struct OnDemand {
    label: &'static str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    made: OnceLock<(wgpu::Texture, wgpu::TextureView)>,
}

impl OnDemand {
    fn new(label: &'static str, width: u32, height: u32, format: wgpu::TextureFormat) -> OnDemand {
        OnDemand { label, width, height, format, made: OnceLock::new() }
    }

    fn get<'a>(&'a self, device: &wgpu::Device) -> (&'a wgpu::Texture, &'a wgpu::TextureView) {
        let (texture, view) = self.made.get_or_init(|| {
            let t = texture(device, self.label, self.width, self.height, self.format);
            let v = t.create_view(&wgpu::TextureViewDescriptor::default());
            (t, v)
        });
        (texture, view)
    }

    /// The texture, if it has been made.
    fn made(&self) -> Option<&wgpu::Texture> {
        self.made.get().map(|(t, _)| t)
    }

    /// Lets the texture go, to be made again when next wanted.
    fn let_go(&mut self) {
        self.made.take();
    }
}

/// Buffers that pixels go to the GPU through, written while mapped and copied in a command
/// encoder's order, then mapped again for the next upload once the GPU is done with them:
/// `queue.write_texture` makes a buffer for every write, which for a layer the canvas's size took
/// several times the copy itself on a tablet. A few are kept (to [`UPLOADS_KEPT`] bytes).
#[derive(Default)]
struct Uploads {
    kept: Mutex<Vec<(wgpu::Buffer, Arc<AtomicU8>)>>,
}

/// An upload buffer's state: on its way back, mapped again, or not mapped (let go).
const UPLOAD_WAITING: u8 = 0;
const UPLOAD_READY: u8 = 1;
const UPLOAD_FAILED: u8 = 2;

/// The most bytes of upload buffers kept between uploads: two layers the size of a large tablet
/// canvas; bigger ones are made for each upload.
const UPLOADS_KEPT: u64 = 96 << 20;

impl Uploads {
    /// A mapped buffer of `size` bytes or more: one kept and back from the GPU, or one waited
    /// for, or else a new one.
    fn take(&self, device: &wgpu::Device, size: u64) -> wgpu::Buffer {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|(_, state)| state.load(Ordering::Acquire) != UPLOAD_FAILED);
        let fits = |kept: &[(wgpu::Buffer, Arc<AtomicU8>)]| {
            kept.iter().position(|(b, state)| b.size() >= size && state.load(Ordering::Acquire) == UPLOAD_READY)
        };
        let _ = crate::poll(device, wgpu::PollType::Poll);
        let mut found = fits(&kept);
        if found.is_none() && kept.iter().any(|(b, _)| b.size() >= size) {
            // one on its way back: waited for rather than another as big made
            let _ = crate::poll(device, wgpu::PollType::wait_indefinitely());
            found = fits(&kept);
        }
        if let Some(i) = found {
            return kept.swap_remove(i).0;
        }
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("upload"),
            size,
            usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: true,
        })
    }

    /// `buffer` back once what used it has been sent: mapped again, and kept while there is room.
    fn give_back(&self, buffer: wgpu::Buffer) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let room = kept.iter().map(|(b, _)| b.size()).sum::<u64>().saturating_add(buffer.size()) <= UPLOADS_KEPT;
        if !room {
            return;
        }
        let state = Arc::new(AtomicU8::new(UPLOAD_WAITING));
        let mapped = state.clone();
        buffer.slice(..).map_async(wgpu::MapMode::Write, move |r| {
            mapped.store(if r.is_ok() { UPLOAD_READY } else { UPLOAD_FAILED }, Ordering::Release);
        });
        kept.push((buffer, state));
    }
}

/// Pictures of the top level's items that aren't being worked on, so only those that are
/// composite each time (and the others' layers needn't be at hand): the background with every
/// item below them, and a run of plain items above them over transparency.
struct Caches {
    /// The top level's items composited live, and every layer in them.
    live: Vec<LayerId>,
    live_layers: HashSet<LayerId>,
    /// The items below them, composited over the background, and what that was made from.
    below: CachePicture,
    below_items: Vec<LayerId>,
    below_key: u64,
    /// The items above them, over transparency, and what from.
    above: CachePicture,
    above_items: Vec<LayerId>,
    above_key: u64,
}

/// One of the composite's caches (see [`Caches`]): a picture the canvas's size and the other half
/// of the ping-pong pair it is made with, an item of a blend mode at a time. On a device of little
/// memory it has none of its own: the composite's is borrowed while it is made (the two are never
/// made at once), its picture settled back into its own texture after each part.
struct CachePicture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    second: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl CachePicture {
    fn new(device: &wgpu::Device, label: &str, width: u32, height: u32, paired: bool) -> CachePicture {
        let made = || {
            let t = texture(device, label, width, height, LAYER_FORMAT);
            let v = t.create_view(&wgpu::TextureViewDescriptor::default());
            (t, v)
        };
        let (texture, view) = made();
        CachePicture { texture, view, second: paired.then(made) }
    }

    /// The pair it is made with: its own second texture, or `borrowed`.
    fn stack<'a>(&'a self, borrowed: &'a OnDemand, device: &'a wgpu::Device) -> Stack<'a> {
        let second = match &self.second {
            Some((t, v)) => Second::Made(t, v),
            None => Second::OnDemand(borrowed, device),
        };
        Stack { first: (&self.texture, &self.view), second }
    }

    /// Whether it borrows the second texture of its pair.
    fn borrows(&self) -> bool {
        self.second.is_none()
    }

    fn textures(&self) -> impl Iterator<Item = &wgpu::Texture> {
        std::iter::once(&self.texture).chain(self.second.as_ref().map(|(t, _)| t))
    }
}

/// How many layers a render reads back to park, at most, and how long it goes on reading them
/// (after the first).
const MOST_PARK_READS: usize = 4;
const PARK_SLICE: std::time::Duration = std::time::Duration::from_millis(6);

/// The room (in layers' textures) a remake keeps free for its next part, letting go of the
/// layers it brought back only so far.
const LET_GO_ROOM: usize = 2 * MOST_PART_ITEMS;

/// The most items a part of a remake composites before it is sent (and the time looked at).
const MOST_PART_ITEMS: usize = 8;

/// The most uniform slots a filter takes: a wide blur's halvings (at most five), its two passes
/// and the filter's own.
const FILTER_SLOTS: usize = 8;

/// How long each render goes on remaking caches before it lets the app go on.
const REMAKE_SLICE: std::time::Duration = std::time::Duration::from_millis(16);

/// Caches being remade a little each render: their textures, how far each has got (the next item
/// and where its stack's result is; none when done or not remade), what they are made from,
/// and the layers worked on, which stay.
struct Remake {
    caches: Caches,
    below: Option<(usize, usize)>,
    above: Option<(usize, usize)>,
    below_items: Vec<LayerId>,
    below_key: u64,
    above_items: Vec<LayerId>,
    above_key: u64,
    keep: HashSet<LayerId>,
    /// For the log: when it started, over how many renders, and the layers brought back for it
    /// and the time that took.
    started: std::time::Instant,
    slices: u32,
    largest_part: usize,
    restored: usize,
    restoring: std::time::Duration,
}

/// How many levels of group textures compositing `doc` takes: down to the deepest group
/// composited on its own (with Animation Assist any group, its frame's onion skin tinted whole).
fn group_levels(doc: &Document) -> usize {
    if doc.animation.is_some() {
        return doc.max_depth();
    }
    let alone = doc.layers().iter().filter(|l| l.kind == LayerKind::Group && !l.passes_through());
    alone.map(|l| doc.depth(l.id) + 1).max().unwrap_or(0)
}

/// Whether item `id` composited over transparency, then over what is below, shows as it does
/// composited straight onto it: normal, and if a group passing through, only of such items.
fn plain(doc: &Document, id: LayerId) -> bool {
    match doc.layer(id) {
        Some(l) if l.kind == LayerKind::Mask => true,
        Some(l) if l.blend != BlendMode::Normal => false,
        Some(l) if l.passes_through() => doc.members(Some(id)).iter().all(|m| plain(doc, *m)),
        _ => true,
    }
}

/// What a top-level item composites from: itself and its mask, or a group and all it holds.
fn item_layers(doc: &Document, item: LayerId) -> Vec<LayerId> {
    let mut layers = vec![item];
    match doc.layer(item).map(|l| l.kind) {
        Some(LayerKind::Group) => layers.extend(doc.contents(item)),
        Some(LayerKind::Paint) => layers.extend(doc.mask_of(item)),
        _ => {}
    }
    layers
}

/// A fingerprint of how `items` composite (with the background, if `background`): every setting
/// of every layer in them, and which layer is shown alone. Their pixels change only through work
/// that drops the caches.
fn items_key(doc: &Document, items: &[LayerId], background: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if background {
        format!("{:?} {}", doc.background, doc.background_visible).hash(&mut h);
    }
    format!("{:?}", doc.solo).hash(&mut h);
    for &item in items {
        for id in item_layers(doc, item) {
            format!("{:?}", doc.layer(id)).hash(&mut h);
        }
    }
    h.finish()
}

impl<'a> Stack<'a> {
    /// Both made already.
    fn pair(textures: &'a [wgpu::Texture; 2], views: &'a [wgpu::TextureView; 2]) -> Stack<'a> {
        let [t0, t1] = textures;
        let [v0, v1] = views;
        Stack { first: (t0, v0), second: Second::Made(t1, v1) }
    }

    /// The second texture, made now if it has to be.
    fn second(&self) -> (&'a wgpu::Texture, &'a wgpu::TextureView) {
        match self.second {
            Second::Made(t, v) => (t, v),
            Second::OnDemand(lazy, device) => lazy.get(device),
        }
    }

    /// Leaves the result in the first texture (where `current` says it is, within `rect`).
    fn settle(&self, encoder: &mut wgpu::CommandEncoder, rect: IRect, current: usize) {
        if current == 1 {
            encoder.copy_texture_to_texture(
                copy_at(self.second().0, rect.x0, rect.y0),
                copy_at(self.first.0, rect.x0, rect.y0),
                extent(rect.width(), rect.height()),
            );
        }
    }
}

fn quad_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    views: [&wgpu::TextureView; 7],
    grains: &wgpu::TextureView,
    grain_sampler: &wgpu::Sampler,
    paper: &wgpu::TextureView,
) -> wgpu::BindGroup {
    let [a, b, c, d, mask, second, clip_mask] = views;
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("layer, stroke, clip, backdrop, grains"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(a) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(b) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(c) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(d) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(grains) },
            wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(grain_sampler) },
            wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(mask) },
            wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(second) },
            wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(clip_mask) },
            wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(paper) },
        ],
    })
}

/// The paper's tile ([`Canvas::set_paper`]): `TEXTURE_SIZE` square, a grey a pixel, every mip
/// level; at first all peak, taking all of the paint.
fn paper_texture(gpu: &Gpu) -> wgpu::Texture {
    let n = TEXTURE_SIZE as u32;
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("paper"),
        size: extent(n, n),
        mip_level_count: n.ilog2() + 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    write_image_levels(gpu, &texture, 0, n, &vec![255; TEXTURE_SIZE * TEXTURE_SIZE]);
    texture
}

/// The layer `first` is clipped to, and that layer's mask: what compositing it reads.
fn clip_base_and_mask(doc: &Document, first: LayerId) -> impl Iterator<Item = LayerId> {
    let base = doc.clip_base(first);
    base.into_iter().chain(base.and_then(|b| doc.mask_of(b)))
}

/// The layers at the start of `rest` (items of a level, bottom up, from just above `base`)
/// clipped to `base`: with it, a clipping group.
fn clipped_run<'a>(doc: &Document, rest: &'a [LayerId], base: LayerId) -> &'a [LayerId] {
    let clipped =
        |id: LayerId| doc.layer(id).is_some_and(|l| l.kind == LayerKind::Paint) && doc.clip_base(id) == Some(base);
    let n = rest.iter().take_while(|id| clipped(**id)).count();
    rest.get(..n).unwrap_or_default()
}

/// A clipping group as it composites: its base and how that shows, the layers clipped to it (just
/// above it), and how each of those shows (none: not at all).
struct ClipGroup<'a> {
    base: &'a Layer,
    look: Look,
    clipped: &'a [LayerId],
    looks: &'a dyn Fn(LayerId) -> Option<Look>,
}

/// How many images of the user's own each of the shape and grain arrays holds at once.
const SOURCE_SLOTS: usize = 8;

/// How many brush files' grains stay on the GPU at their own size.
const FULL_GRAINS_HELD: usize = 3;

/// The most shape images a stroke's own set holds (see [`Canvas::use_tip_set`]).
pub const MOST_TIPS: u32 = 255;

/// What a stroke's own shapes are, and how they colour its stamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TipKind {
    /// How much each pixel paints, in the stroke's colour.
    #[default]
    Mask = 0,
    /// Pictures: each pixel paints its own colour, as far as it is opaque.
    Picture = 1,
    /// Each pixel's grey sets the colour's lightness (a middle grey keeping it as it is, as far as
    /// the stamp's lightness strength goes), as far as it is opaque.
    Lightness = 2,
    /// Each pixel's grey picks a colour between the stroke's (black) and its secondary colour
    /// (white), as far as it is opaque.
    Gradient = 3,
}

impl TipKind {
    /// Bytes a pixel of its images take.
    pub fn channels(self) -> u32 {
        if self == TipKind::Mask { 1 } else { 4 }
    }
}

/// Brush files' grains or shapes at their own size, each an array with its mip levels, the image in its first
/// layer: only the last few used, so that their memory doesn't grow with the brushes.
#[derive(Default)]
struct FullGrains {
    held: Vec<(u64, wgpu::TextureView, u64)>,
    clock: u64,
}

impl FullGrains {
    /// Has the image `id` ready; false if `pixels` aren't `side` square.
    fn hold(&mut self, gpu: &Gpu, id: u64, side: u32, pixels: &[u8]) -> bool {
        self.hold_set(gpu, id, side, &[pixels], 1)
    }

    /// Has the images `id` ready, one to a layer in their order, `channels` bytes a pixel (1 grey,
    /// 4 RGBA straight, held premultiplied); false if any isn't `side` square, there are none or
    /// more than [`MOST_TIPS`].
    fn hold_set(&mut self, gpu: &Gpu, id: u64, side: u32, images: &[&[u8]], channels: u32) -> bool {
        self.clock += 1;
        let clock = self.clock;
        if let Some(slot) = self.held.iter_mut().find(|slot| slot.0 == id) {
            slot.2 = clock;
            return true;
        }
        let square = (side as usize).pow(2) * channels as usize;
        let most = MOST_TIPS.min(gpu.device.limits().max_texture_array_layers.saturating_sub(1)) as usize;
        if !side.is_power_of_two()
            || !matches!(channels, 1 | 4)
            || images.is_empty()
            || images.len() > most
            || images.iter().any(|i| i.len() != square)
        {
            return false;
        }
        let layers = gpu.array_layers(images.len() as u32).max(gpu.array_layers_least());
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("full grain"),
            size: wgpu::Extent3d { width: side, height: side, depth_or_array_layers: layers },
            mip_level_count: side.ilog2() + 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: if channels == 4 { wgpu::TextureFormat::Rgba8Unorm } else { wgpu::TextureFormat::R8Unorm },
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        for (layer, pixels) in images.iter().enumerate() {
            if channels == 4 {
                // premultiplied, so that its smaller levels don't darken its edges
                let premultiplied: Vec<u8> = pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b, a]| {
                        let by = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
                        [by(r), by(g), by(b), a]
                    })
                    .collect();
                write_image_levels_of(gpu, &texture, layer as u32, side, &premultiplied, 4);
            } else {
                write_image_levels(gpu, &texture, layer as u32, side, pixels);
            }
        }
        if self.held.len() >= FULL_GRAINS_HELD
            && let Some(oldest) = self.held.iter().enumerate().min_by_key(|(_, slot)| slot.2).map(|(i, _)| i)
        {
            self.held.swap_remove(oldest);
        }
        self.held.push((id, array_view(&texture), clock));
        true
    }

    /// Has the grey image `id` ready from `levels` (`side` square and its smaller levels after it,
    /// as [`grey_levels`] gives them); false if they aren't that.
    fn hold_levels(&mut self, gpu: &Gpu, id: u64, side: u32, levels: &[u8]) -> bool {
        self.clock += 1;
        let clock = self.clock;
        if let Some(slot) = self.held.iter_mut().find(|slot| slot.0 == id) {
            slot.2 = clock;
            return true;
        }
        if !side.is_power_of_two() || levels.len() != levels_bytes(side) {
            return false;
        }
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("full grain"),
            size: wgpu::Extent3d { width: side, height: side, depth_or_array_layers: gpu.array_layers_least() },
            mip_level_count: side.ilog2() + 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let (mut at, mut size) = (0, side);
        for mip in 0..side.ilog2() + 1 {
            let bytes = (size * size) as usize;
            let Some(level) = levels.get(at..at + bytes) else { return false };
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: mip,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                level,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size), rows_per_image: Some(size) },
                wgpu::Extent3d { width: size, height: size, depth_or_array_layers: 1 },
            );
            at += bytes;
            size = (size / 2).max(1);
        }
        if self.held.len() >= FULL_GRAINS_HELD
            && let Some(oldest) = self.held.iter().enumerate().min_by_key(|(_, slot)| slot.2).map(|(i, _)| i)
        {
            self.held.swap_remove(oldest);
        }
        self.held.push((id, array_view(&texture), clock));
        true
    }

    fn view(&self, id: u64) -> Option<&wgpu::TextureView> {
        self.held.iter().find(|slot| slot.0 == id).map(|slot| &slot.1)
    }
}

/// A grey image `side` (a power of two) square with its smaller levels after it, each the 2×2
/// average of the one before (as the GPU holds a brush file's image), down to one pixel: a big
/// brush image made ready off the thread that draws, for [`Canvas::use_full_shape_levels`]. None
/// if `pixels` aren't that square.
pub fn grey_levels(pixels: &[u8], side: u32) -> Option<Vec<u8>> {
    let mut size = side as usize;
    if !side.is_power_of_two() || pixels.len() != size * size {
        return None;
    }
    let mut all = Vec::with_capacity(levels_bytes(side));
    all.extend_from_slice(pixels);
    let mut level = pixels.to_vec();
    while size > 1 {
        level = half_size(&level, size);
        size /= 2;
        all.extend_from_slice(&level);
    }
    Some(all)
}

/// How many bytes a grey image `side` (a power of two) square takes with its smaller levels.
fn levels_bytes(side: u32) -> usize {
    (0..side.ilog2() + 1).map(|mip| ((side >> mip) as usize).pow(2)).sum()
}

/// The spare layers of a brush image array, after the shipped images: which image of the user's
/// own each holds, and when it was last used (the longest unused gives way).
struct SourceSlots {
    first: u32,
    held: Vec<(u64, u64)>,
    clock: u64,
}

impl SourceSlots {
    fn after(shipped: usize) -> SourceSlots {
        SourceSlots { first: shipped as u32, held: Vec::new(), clock: 0 }
    }

    /// The layer of `texture` holding `source`, put there if it isn't.
    fn layer(&mut self, gpu: &Gpu, texture: &wgpu::Texture, source: &Source) -> u32 {
        self.clock += 1;
        let clock = self.clock;
        if let Some(i) = self.held.iter().position(|&(id, _)| id == source.id) {
            if let Some(slot) = self.held.get_mut(i) {
                slot.1 = clock;
            }
            return self.first + i as u32;
        }
        let i = if self.held.len() < SOURCE_SLOTS {
            self.held.push((source.id, clock));
            self.held.len() - 1
        } else {
            let oldest = self.held.iter().enumerate().min_by_key(|(_, slot)| slot.1).map_or(0, |(i, _)| i);
            if let Some(slot) = self.held.get_mut(oldest) {
                *slot = (source.id, clock);
            }
            oldest
        };
        let layer = self.first + i as u32;
        write_brush_image(gpu, texture, layer, &source.pixels);
        layer
    }
}

/// One white texel standing in for an array of brush images, until a canvas wants them.
fn stand_in_images(gpu: &Gpu, label: &str) -> wgpu::Texture {
    let layers = gpu.array_layers_least();
    gpu.device.create_texture_with_data(
        &gpu.queue,
        &wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: layers },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        &vec![255; layers as usize],
    )
}

/// Greyscale brush images as one array texture with a full mip chain (each level a 2×2 average
/// of the one above), with [`SOURCE_SLOTS`] spare layers after them.
fn brush_images(gpu: &Gpu, label: &str, images: &[GrayImage]) -> wgpu::Texture {
    let n = TEXTURE_SIZE as u32;
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: n,
            height: n,
            depth_or_array_layers: gpu.array_layers((images.len() + SOURCE_SLOTS) as u32),
        },
        mip_level_count: n.ilog2() + 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    for (layer, image) in images.iter().enumerate() {
        write_brush_image(gpu, &texture, layer as u32, &image.pixels);
    }
    texture
}

/// One brush image (`TEXTURE_SIZE` square) into `layer` of `texture`, every mip level.
fn write_brush_image(gpu: &Gpu, texture: &wgpu::Texture, layer: u32, pixels: &[u8]) {
    write_image_levels(gpu, texture, layer, TEXTURE_SIZE as u32, pixels);
}

/// A greyscale image `n` square into `layer` of `texture`, every mip level.
fn write_image_levels(gpu: &Gpu, texture: &wgpu::Texture, layer: u32, n: u32, pixels: &[u8]) {
    write_image_levels_of(gpu, texture, layer, n, pixels, 1);
}

/// [`write_image_levels`] for an image of `channels` bytes a pixel.
fn write_image_levels_of(gpu: &Gpu, texture: &wgpu::Texture, layer: u32, n: u32, pixels: &[u8], channels: u32) {
    let mut level = pixels.to_vec();
    let mut size = n;
    for mip in 0..n.ilog2() + 1 {
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: mip,
                origin: wgpu::Origin3d { x: 0, y: 0, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            &level,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size * channels), rows_per_image: Some(size) },
            wgpu::Extent3d { width: size, height: size, depth_or_array_layers: 1 },
        );
        if size > 1 {
            level = if channels == 1 {
                half_size(&level, size as usize)
            } else {
                half_size_of(&level, size as usize, channels as usize)
            };
            size /= 2;
        }
    }
}

/// [`half_size`] for an image of `channels` bytes a pixel, each channel on its own.
fn half_size_of(pixels: &[u8], size: usize, channels: usize) -> Vec<u8> {
    let half = size / 2;
    let at = |x: usize, y: usize, c: usize| u32::from(pixels.get((y * size + x) * channels + c).copied().unwrap_or(0));
    let mut out = Vec::with_capacity(half * half * channels);
    for y in 0..half {
        for x in 0..half {
            for c in 0..channels {
                let sum = at(2 * x, 2 * y, c)
                    + at(2 * x + 1, 2 * y, c)
                    + at(2 * x, 2 * y + 1, c)
                    + at(2 * x + 1, 2 * y + 1, c);
                out.push(((sum + 2) / 4) as u8);
            }
        }
    }
    out
}

/// A square greyscale image at half the size: each pixel the average of four.
fn half_size(pixels: &[u8], size: usize) -> Vec<u8> {
    let half = size / 2;
    let at = |x: usize, y: usize| u32::from(pixels.get(y * size + x).copied().unwrap_or(0));
    let mut out = Vec::with_capacity(half * half);
    for y in 0..half {
        for x in 0..half {
            let sum = at(2 * x, 2 * y) + at(2 * x + 1, 2 * y) + at(2 * x, 2 * y + 1) + at(2 * x + 1, 2 * y + 1);
            out.push(((sum + 2) / 4) as u8);
        }
    }
    out
}

/// The stamp shader's shapes, grains and selection, and its two samplers.
fn brush_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    [shapes, grains, mask]: [&wgpu::TextureView; 3],
    [shape_sampler, grain_sampler]: [&wgpu::Sampler; 2],
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("shapes, grains and the selection"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(shapes) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(grains) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(shape_sampler) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(grain_sampler) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(mask) },
        ],
    })
}

/// A one-channel texture of coverage, `width` × `height`, from `data` (one byte a pixel).
/// The rectangle holding every pixel `rows` (whole rows of a coverage `width` pixels wide, the
/// first of them row `first`) selects any of; empty where none is.
/// A fill stroke's region as its stroke texture (in `format`) holds paint: `colour` (0..1) over
/// `coverage` (a byte a pixel), premultiplied; half floats, or 8 bits a channel.
fn region_texels(format: wgpu::TextureFormat, colour: [f32; 3], coverage: &[u8]) -> Vec<u8> {
    let [r, g, b] = colour;
    if format == STROKE_FORMAT {
        let mut out = Vec::with_capacity(coverage.len() * 8);
        for &c in coverage {
            let a = f32::from(c) / 255.0;
            for v in [r * a, g * a, b * a, a] {
                out.extend_from_slice(&half_bits(v).to_le_bytes());
            }
        }
        out
    } else {
        let byte = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        let mut out = Vec::with_capacity(coverage.len() * 4);
        for &c in coverage {
            let a = f32::from(c) / 255.0;
            out.extend_from_slice(&[byte(r * a), byte(g * a), byte(b * a), c]);
        }
        out
    }
}

/// `v` (0..1, clamped) as a half float's bits, to the nearest.
fn half_bits(v: f32) -> u16 {
    let bits = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;
    // a half's exponent
    let e = exp - 127 + 15;
    if exp == 0 || e < -10 {
        return 0;
    }
    if e <= 0 {
        // too small for a normal half: one of its subnormals, 2^-24 apart
        let m = mant | 0x0080_0000;
        let shift = (14 - e) as u32;
        return ((m + (1 << (shift - 1))) >> shift) as u16;
    }
    let half = ((e as u32) << 10) | (mant >> 13);
    let rest = mant & 0x1fff;
    let up = rest > 0x1000 || (rest == 0x1000 && half & 1 == 1);
    (half + u32::from(up)) as u16
}

fn coverage_bounds(rows: &[u8], width: u32, first: usize) -> IRect {
    use procraft_engine::selection::{first_set, last_set};
    let w = (width as usize).max(1);
    let mut bounds = IRect::EMPTY;
    for (j, row) in rows.chunks(w).enumerate() {
        let (Some(left), Some(right)) = (first_set(row), last_set(row)) else {
            continue;
        };
        let y = i32::try_from(first + j).unwrap_or(i32::MAX);
        let at = |x: usize| i32::try_from(x).unwrap_or(i32::MAX);
        bounds = bounds.union(IRect::new(at(left), y, at(right).saturating_add(1), y.saturating_add(1)));
    }
    bounds
}

/// A texture of the coverage `data` (`width` × `height`, a byte a pixel), of which only the rows of
/// `bounds` (where any is) are sent: a texture starts clear.
fn coverage_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    (width, height): (u32, u32),
    data: &[u8],
    bounds: IRect,
) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("selection"),
        size: extent(width, height),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let rows = bounds.intersect(IRect::from_size(width, height));
    let (y0, y1) = (rows.y0.max(0).cast_unsigned(), rows.y1.max(0).cast_unsigned());
    let sent = data.get(y0 as usize * width as usize..y1 as usize * width as usize).filter(|_| !rows.is_empty());
    if let Some(sent) = sent {
        queue.write_texture(
            copy_at(&texture, 0, rows.y0),
            sent,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width), rows_per_image: Some(y1 - y0) },
            extent(width, y1 - y0),
        );
    }
    texture
}

/// A 3D colour table `grid` on a side (RGBA8, blue varying fastest, then green, then red) and
/// its sampler, bound for the display.
fn lut_bind(gpu: &Gpu, layout: &wgpu::BindGroupLayout, grid: u32, rgba: &[u8]) -> wgpu::BindGroup {
    let size = wgpu::Extent3d { width: grid, height: grid, depth_or_array_layers: grid };
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("colour table"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * grid), rows_per_image: Some(grid) },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("colour table"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("colour table"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
        ],
    })
}

fn sampled_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sampled"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
        ],
    })
}

fn uniforms(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, slots: u64) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("uniforms"),
        size: slots * SLOT,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("uniforms"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &buffer,
                offset: 0,
                size: NonZeroU64::new(UNIFORM_SIZE),
            }),
        }],
    });
    (buffer, bind)
}

/// Uniform slots for `count` smudge stamps.
fn spare_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("smudge spare"),
        size: 16,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    })
}

fn wet_params(device: &wgpu::Device, count: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wet passes"),
        size: count.max(1) * WET_PASS_SIZE.div_ceil(SLOT) * SLOT,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn smudge_params(device: &wgpu::Device, count: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("smudge stamps"),
        size: count.max(1) * SLOT,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn stamp_buffer(device: &wgpu::Device, capacity: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("stamps"),
        size: capacity.max(1) * size_of::<StampInstance>() as u64,
        // (read as storage by the stamps laid by their stroke's rule)
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn render_pass<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    label: &str,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'e> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    })
}

fn scissor(pass: &mut wgpu::RenderPass<'_>, r: IRect) {
    let x = u32::try_from(r.x0).unwrap_or(0);
    let y = u32::try_from(r.y0).unwrap_or(0);
    pass.set_scissor_rect(x, y, r.width(), r.height());
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 }
}

fn copy_at(texture: &wgpu::Texture, x: i32, y: i32) -> wgpu::TexelCopyTextureInfo<'_> {
    wgpu::TexelCopyTextureInfo {
        texture,
        mip_level: 0,
        origin: wgpu::Origin3d { x: u32::try_from(x).unwrap_or(0), y: u32::try_from(y).unwrap_or(0), z: 0 },
        aspect: wgpu::TextureAspect::All,
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// Reads a texture of 4-byte pixels back from the GPU, rows top to bottom without padding: a big
/// one in strips of rows (see [`READ_STRIP_BYTES`]), two on their way at a time. What can't be
/// had, on the GPU or here, is an error, not a crash.
pub fn read_texture(gpu: &Gpu, texture: &wgpu::Texture, width: u32, height: u32) -> Result<Vec<u8>, GpuError> {
    let rows = strip_rows(width, READ_STRIP_BYTES.min(gpu.device.limits().max_buffer_size));
    if rows >= height {
        return start_reading(gpu, texture, width, height).pixels();
    }
    let total = width as usize * height as usize * 4;
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|e| GpuError::Readback(format!("no memory for {total} bytes: {e}")))?;
    let mut coming = std::collections::VecDeque::new();
    let mut y = 0;
    while y < height {
        let to = height.min(y.saturating_add(rows));
        let strip = IRect::new(0, y as i32, width as i32, to as i32);
        coming.push_back(start_reading_part(gpu, texture, strip));
        if coming.len() > 1
            && let Some(read) = coming.pop_front()
        {
            out.extend_from_slice(&read.pixels()?);
        }
        y = to;
    }
    for read in coming {
        out.extend_from_slice(&read.pixels()?);
    }
    Ok(out)
}

/// The most bytes a strip of a whole texture read back takes (see [`read_texture`]), or the device's
/// most for a buffer if that is less: the canvas exported whole took a buffer the CPU can see as
/// big as the picture (256 MB for 8192 square), which a GPU short of memory couldn't make room for
/// (and one over the device's most for a buffer can't be made at all).
const READ_STRIP_BYTES: u64 = 16 << 20;

/// How many rows of a texture `width` pixels wide a strip of at most `most` bytes read back takes,
/// its rows padded as copies to buffers have them (one row at least).
fn strip_rows(width: u32, most: u64) -> u32 {
    let padded = padded_row(width);
    u32::try_from(most / padded.max(1)).unwrap_or(u32::MAX).max(1)
}

/// A row of `width` 4-byte pixels as a copy to a buffer lays it: padded to
/// [`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`].
fn padded_row(width: u32) -> u64 {
    let align = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    (u64::from(width) * 4).div_ceil(align) * align
}

/// Pixels on their way back from the GPU: their copy is queued (under whatever lock guards what
/// they are copied from), and waited for later, the lock let go ([`Readback::pixels`]).
pub enum Readback {
    /// Already here.
    Ready(Vec<u8>),
    /// A parked layer's compressed pixels, decoded when they are asked for.
    Packed(Packed),
    /// The copy couldn't be made (why): nothing is coming.
    Failed(String),
    Copying {
        device: wgpu::Device,
        /// Whether the device has been lost (see [`Gpu::is_lost`]).
        lost: Arc<AtomicBool>,
        /// The buffer and how much of it the pixels take; kept for the next readback after.
        buffer: wgpu::Buffer,
        size: u64,
        kept: Arc<Mutex<Vec<wgpu::Buffer>>>,
        /// A row's bytes, and as the copy pads it.
        row: usize,
        padded: usize,
        mapped: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    },
}

/// A parked layer's pixels as [`Readback::Packed`] holds them: its compressed rows (shared with
/// the canvas, never changed) and the canvas's size.
pub struct Packed {
    parked: Parked,
    width: u32,
    height: u32,
}

/// The layers' coverage at a point, as [`Canvas::start_alphas_at`] started reading it.
#[derive(Default)]
pub struct PendingAlphas {
    /// The paint layers in the document's order, those read from the GPU, and the parked ones'.
    paint: Vec<LayerId>,
    ids: Vec<LayerId>,
    parked: HashMap<LayerId, u8>,
    read: Option<Readback>,
}

impl PendingAlphas {
    /// Each paint layer's coverage (alpha, 0 to 255), in the document's order, once the GPU has
    /// copied it.
    pub fn alphas(self) -> Result<Vec<(LayerId, u8)>, GpuError> {
        let read: HashMap<LayerId, u8> = match self.read {
            Some(read) => {
                let pixels = read.pixels()?;
                self.ids.iter().enumerate().map(|(i, id)| (*id, pixels.get(4 * i + 3).copied().unwrap_or(0))).collect()
            }
            None => HashMap::new(),
        };
        Ok(self.paint.iter().filter_map(|id| Some((*id, *read.get(id).or_else(|| self.parked.get(id))?))).collect())
    }
}

/// The most bytes of readback buffers kept: two layers the size of a large tablet canvas.
const READBACKS_KEPT: u64 = 96 << 20;

impl Readback {
    /// How many bytes the pixels take.
    pub fn bytes(&self) -> usize {
        match self {
            Readback::Ready(p) => p.len(),
            Readback::Packed(p) => p.width as usize * p.height as usize * 4,
            Readback::Failed(_) => 0,
            Readback::Copying { size, .. } => usize::try_from(*size).unwrap_or(usize::MAX),
        }
    }

    /// The pixels (4 bytes each, rows top to bottom without padding), once the GPU has copied
    /// them.
    pub fn pixels(self) -> Result<Vec<u8>, GpuError> {
        let (device, buffer, size, kept, row, padded, mapped) = match self {
            Readback::Ready(p) => return Ok(p),
            Readback::Packed(p) => {
                return p
                    .parked
                    .pixels(p.width, p.height)
                    .ok_or_else(|| GpuError::Readback("a parked layer damaged".into()));
            }
            Readback::Failed(why) => return Err(GpuError::Readback(why)),
            Readback::Copying { device, lost, buffer, size, kept, row, padded, mapped } => {
                if lost.load(Ordering::Relaxed) {
                    return Err(GpuError::Lost);
                }
                (device, buffer, size, kept, row, padded, mapped)
            }
        };
        // a device lost or out of memory meanwhile is an error, not a panic as in wgpu's own wait
        crate::poll(&device, wgpu::PollType::wait_indefinitely())?;
        mapped.recv().map_err(|e| GpuError::Readback(e.to_string()))?.map_err(|e| GpuError::Readback(e.to_string()))?;
        let view = buffer.slice(..size).get_mapped_range().map_err(|e| GpuError::Readback(e.to_string()))?;
        let mut out = Vec::with_capacity(row * (view.len() / padded.max(1)));
        for chunk in view.chunks(padded.max(1)) {
            out.extend_from_slice(chunk.get(..row).unwrap_or(chunk));
        }
        drop(view);
        buffer.unmap();
        // kept for the next readback while there is room
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.iter().map(wgpu::Buffer::size).sum::<u64>().saturating_add(buffer.size()) <= READBACKS_KEPT {
            kept.push(buffer);
        }
        Ok(out)
    }
}

/// How many layers `width` x `height` a canvas keeps on the GPU at once with textures' budget
/// `budget` bytes (0: no limit; one at least).
pub fn most_resident(budget: u64, width: u32, height: u32) -> usize {
    let per = u64::from(width) * u64::from(height) * 4;
    if budget == 0 { usize::MAX } else { usize::try_from(budget / per.max(1)).unwrap_or(usize::MAX).max(1) }
}

/// Starts reading a texture of 4-byte pixels back from the GPU: its copy is queued now.
pub fn start_reading(gpu: &Gpu, texture: &wgpu::Texture, width: u32, height: u32) -> Readback {
    start_reading_part(gpu, texture, IRect::from_size(width, height))
}

/// [`start_reading`] for the pixels inside `rect` (on the texture, not empty) only.
fn start_reading_part(gpu: &Gpu, texture: &wgpu::Texture, rect: IRect) -> Readback {
    #[cfg(target_arch = "wasm32")]
    {
        return crate::web::read(gpu, texture, rect);
    }
    let (width, height) = (rect.width(), rect.height());
    let row = width as usize * 4;
    let padded = usize::try_from(padded_row(width)).unwrap_or(usize::MAX);
    let size = padded_row(width).saturating_mul(u64::from(height));
    let buffer = gpu.readback_buffer(size);
    // a texture there was no memory for (or one its device let go) copies nothing, and the buffer
    // would give back what it held before, another layer's pixels perhaps: the read fails instead
    let invalid = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("readback") });
    gpu.copy_texture_to_buffer(
        &mut encoder,
        copy_at(texture, rect.x0, rect.y0),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded as u32),
                rows_per_image: Some(height),
            },
        },
        extent(width, height),
    );
    gpu.queue.submit([encoder.finish()]);
    if let Some(e) = pollster::block_on(invalid.pop()) {
        return Readback::Failed(e.to_string());
    }
    let (tx, rx) = mpsc::channel();
    buffer.slice(..size).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let kept = gpu.readbacks.clone();
    let (device, lost) = (gpu.device.clone(), gpu.lost.clone());
    Readback::Copying { device, lost, buffer, size, kept, row, padded, mapped: rx }
}

#[cfg(test)]
mod tests {
    /// A stroke laid again over frames lays less a frame once the GPU is seen to fall well behind
    /// what a frame records (a GPU went on 30 to 150 ms after each frame of a big brush's end), as
    /// much as it gets through in [`super::RELAY_GPU_MS`]; as much as the recording time allows
    /// while it keeps up; and some big stamps at least.
    #[test]
    fn a_stroke_laid_again_lays_less_a_frame_while_the_gpu_falls_behind() {
        use super::{RELAY_BEHIND, RELAY_GPU_MS, RELAY_LEAST, relay_budget};
        let work = 400u64 << 20;
        assert_eq!(relay_budget(work, RELAY_GPU_MS * 0.5), u64::MAX, "kept up");
        assert_eq!(relay_budget(work, RELAY_GPU_MS * RELAY_BEHIND), u64::MAX, "about kept up");
        assert_eq!(relay_budget(work, RELAY_GPU_MS * 5.0), work / 5, "five times as long");
        assert_eq!(relay_budget(work, 150.0), (work as f64 * RELAY_GPU_MS / 150.0) as u64);
        assert_eq!(relay_budget(RELAY_LEAST, 1000.0), RELAY_LEAST, "the least");
    }

    use super::*;

    /// The stroke's carry goes from one of a symmetry's copies to another only before a piece that
    /// works in another's: what the next stamp of the copy going out reads of it goes aside, and what
    /// the coming copy's piece reads from its stamps before comes back; a piece that works in no
    /// carry changes nothing.
    #[test]
    fn a_symmetry_s_copies_take_turns_in_the_stroke_s_carry() {
        let piece = |copy: usize, uniform: SmudgeUniform, pipes: &[smudge::Pipe]| smudge::Piece {
            uniforms: vec![uniform],
            dispatches: pipes.iter().map(|&pipe| (pipe, 0, [1, 1])).collect(),
            listed: 0,
            reach: IRect::EMPTY,
            writes: IRect::EMPTY,
            work: true,
            kept: false,
            carry: copy,
        };
        let zeroed: SmudgeUniform = bytemuck::Zeroable::zeroed();
        // a smudge stamp: the cells it reads from the stamp before (-1: none), and those it reaches
        let smudged = |copy, kept, half| {
            piece(copy, SmudgeUniform { kept, half, ..zeroed }, &[smudge::Pipe::Carry, smudge::Pipe::Deposit])
        };
        let put_together = piece(0, zeroed, &[smudge::Pipe::Synthesize]);
        let pieces =
            [smudged(0, -1, 5), smudged(0, 5, 6), smudged(1, -1, 5), put_together, smudged(1, 5, 7), smudged(0, 6, 6)];
        let (overs, resident) = carry_hand_overs(None, &pieces);
        assert_eq!(
            overs,
            [(2, Some((0, Kept::Cells(6))), (1, Kept::Nothing)), (5, Some((1, Kept::Cells(7))), (0, Kept::Cells(6)))]
        );
        assert_eq!(resident, Some((0, Kept::Cells(6))));
        // going on in a later render, and after the stroke began again (nothing to put aside)
        let (overs, _) = carry_hand_overs(resident, &[smudged(1, 7, 7)]);
        assert_eq!(overs, [(0, Some((0, Kept::Cells(6))), (1, Kept::Cells(7)))]);
        assert!(carry_hand_overs(None, &[smudged(1, -1, 4)]).0.is_empty());
        // wet paint's passes: the plot each carried over, the two kept plots taking turns
        let plots = |copy, first: bool, index, carried, plot| {
            let kept = if first { -1 } else { 0 };
            let u = SmudgeUniform { mode: 1, kept, index, carried, plot, count: 3, ..zeroed };
            piece(copy, u, &[smudge::Pipe::WetPlots, smudge::Pipe::DepositRun])
        };
        let (overs, resident) =
            carry_hand_overs(None, &[plots(0, true, 0, 1, 16), plots(1, true, 0, 1, 16), plots(0, false, 1, 16, 32)]);
        let carried = Kept::Plot { which: 1, texels: 256 };
        assert_eq!(overs, [(1, Some((0, carried)), (1, Kept::Nothing)), (2, Some((1, carried)), (0, carried))]);
        assert_eq!(resident, Some((0, Kept::Plot { which: 0, texels: 1024 })));
    }

    /// Pictures of every size up to a few dozen, painted in patches with clear between (as a
    /// layer is), the shrunken ones and the painted bounds as the old pixel-at-a-time ways give.
    #[test]
    fn a_parked_layers_pictures_are_made_as_they_were() {
        let mut seed = 12345u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        for (w, h) in [(1, 1), (3, 7), (40, 9), (64, 64), (193, 50), (37, 410), (500, 300)] {
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    // patches: clear where (x / 5 + y / 3) is odd
                    if (x / 5 + y / 3) % 2 == 0 && (x + y) % 11 != 0 {
                        let i = ((y * w + x) * 4) as usize;
                        let a = next();
                        rgba[i..i + 4].copy_from_slice(&[next().min(a), next().min(a), next().min(a), a]);
                    }
                }
            }
            let t = Thumbnail { width: w, height: h, rgba };
            for side in [1, 5, 16, 64, 192, 1000] {
                let fast = shrink(&t, side);
                let slow = shrink_slowly(&t, side);
                assert_eq!((fast.width, fast.height), (slow.width, slow.height), "{w}x{h} to {side}");
                assert!(fast.rgba == slow.rgba, "{w}x{h} to {side}: pixels differ");
            }
            let alpha = |p: [u8; 4]| p[3] > 0;
            let bounds = painted_bounds(&t, alpha);
            assert_eq!(bounds, painted_bounds_slowly(&t, alpha), "{w}x{h} bounds");
            if let Some(b) = bounds {
                let fast = shrink_part(&t.rgba, w, b, 64);
                let slow = shrink_slowly(&crop(&t, b), 64);
                assert!(fast.rgba == slow.rgba && fast.width == slow.width, "{w}x{h} part");
            }
        }
    }

    std::thread_local! {
        /// The label of textures this thread can't make, as past the GPU's memory.
        static FAILING: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    }

    /// Whether a texture labelled `label` is to fail on this thread.
    pub(super) fn fails(label: &str) -> bool {
        FAILING.with(|f| f.get() == Some(label))
    }

    /// A big texture (a canvas's composite, as an export reads it) comes back in strips: what the
    /// GPU holds for it at its fullest stays within two strips and the allocator's own blocks, not
    /// the whole picture (128 MB here; 256 MB for 8192 square), and the pixels are the same as
    /// read whole.
    #[test]
    fn a_big_texture_comes_back_in_strips_holding_two_at_most() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let Ok(gpu) = Gpu::headless() else { return };
        let reserved = |gpu: &Gpu| gpu.device.generate_allocator_report().map(|r| r.total_reserved_bytes);
        // (where the device can't tell what it holds, OpenGL's, the pixels are checked alone)
        let told = reserved(&gpu).is_some();
        let (w, h) = (8192u32, 4096u32);
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("big"),
            size: extent(w, h),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let at = |x: u32, y: u32| [x as u8, y as u8, ((x >> 8) ^ (y >> 4)) as u8, 255 - (x as u8 ^ y as u8)];
        // written a band at a time
        for y0 in (0..h).step_by(256) {
            let band: Vec<u8> = (y0..y0 + 256).flat_map(|y| (0..w).flat_map(move |x| at(x, y))).collect();
            gpu.queue.write_texture(
                copy_at(&texture, 0, y0 as i32),
                &band,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(256) },
                extent(w, 256),
            );
            gpu.flush();
        }
        gpu.let_go_of_kept_buffers();
        gpu.flush();
        let before = reserved(&gpu).unwrap_or(0);
        let (peak, stop) = (Arc::new(AtomicU64::new(before)), Arc::new(AtomicBool::new(false)));
        let sampler = {
            let (gpu, peak, stop) = (gpu.clone(), Arc::clone(&peak), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(reserved(&gpu).unwrap_or(0), Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            })
        };
        let pixels = read_texture(&gpu, &texture, w, h).unwrap();
        stop.store(true, Ordering::Relaxed);
        sampler.join().unwrap();
        let held = peak.load(Ordering::Relaxed).max(reserved(&gpu).unwrap_or(0)) - before;
        println!("read back {} MB: {} MB held on the GPU at the fullest", (w * h * 4) >> 20, held >> 20);
        assert_eq!(pixels.len(), (w * h * 4) as usize);
        for (x, y) in [(0, 0), (8191, 0), (17, 511), (4000, 512), (1, 2047), (8000, 2048), (8191, 4095)] {
            let i = ((y * w + x) * 4) as usize;
            assert_eq!(pixels[i..i + 4], at(x, y), "({x}, {y})");
        }
        assert!(pixels.chunks(4 * w as usize).enumerate().all(|(y, row)| row[..4] == at(0, y as u32)));
        // two strips on their way, and up to as much again of the allocator's blocks around them
        assert!(!told || held <= 4 * READ_STRIP_BYTES, "{held} bytes held reading {} back", w * h * 4);
        assert_eq!(gpu.errors(), 0);
    }

    #[test]
    fn a_canvas_made_for_filling_holds_no_layer_textures_until_they_come() {
        use procraft_engine::document::Document;
        let Ok(gpu) = Gpu::headless() else { return };
        let mut doc = Document::new(512, 512);
        for _ in 0..7 {
            doc.add_layer();
        }
        let held = || {
            gpu.flush();
            gpu.device.generate_allocator_report().map_or(0, |r| r.total_allocated_bytes)
        };
        let before = held();
        let mut canvas = Canvas::unfilled(&gpu, &doc).unwrap();
        let unfilled = held() - before;
        canvas.fill_rest(&gpu, &doc);
        // where the device can't say, there is nothing to compare
        let layers = 8 * 512 * 512 * 4;
        assert!(before == 0 || held() - before - unfilled >= layers);
    }

    #[test]
    fn the_history_takes_from_the_room_for_layers() {
        use procraft_engine::document::Document;
        use procraft_engine::stroke::Stamp;
        let Ok(gpu) = Gpu::headless() else { return };
        let mut doc = Document::new(64, 64);
        let per = 64 * 64 * 4;
        let mut canvas = Canvas::new(&gpu, &doc).unwrap();
        canvas.set_resident_budget(4 * per);
        assert_eq!(canvas.most_resident(), 4);
        let id = doc.current();
        // each stroke over the whole layer keeps a layer's worth to undo
        for _ in 0..2 {
            canvas.begin_stroke(id, StrokeStyle::new(StrokeTool::Paint, [0.0; 3], 1.0));
            canvas.add_stamps(&[Stamp::round(procraft_engine::geom::Vec2::new(32.0, 32.0), 64.0, 1.0)]);
            canvas.end_stroke();
            canvas.render(&gpu, &mut doc, None);
        }
        assert!(canvas.history_bytes() >= 2 * per);
        assert_eq!(canvas.most_resident(), 2);
        // never none
        canvas.set_resident_budget(per);
        assert_eq!(canvas.most_resident(), 1);
    }

    #[test]
    fn with_little_memory_the_history_keeps_to_half_the_room_for_layers() {
        use procraft_engine::document::Document;
        let Ok(gpu) = Gpu::headless() else { return };
        let doc = Document::new(64, 64);
        let mut canvas = Canvas::new(&gpu, &doc).unwrap();
        // no budget: the history's own bound
        assert_eq!(canvas.history_most(), MAX_UNDO_BYTES);
        // a tablet of 4 GB (a quarter of it for the layers' textures): half that; of 3 GB likewise
        canvas.set_resident_budget(1 << 30);
        assert_eq!(canvas.history_most(), 512 << 20);
        canvas.set_resident_budget(750 << 20);
        assert_eq!(canvas.history_most(), 375 << 20);
        // a device of plenty keeps the history's own bound, and none goes below the least
        canvas.set_resident_budget(3 << 30);
        assert_eq!(canvas.history_most(), MAX_UNDO_BYTES);
        canvas.set_resident_budget(64 << 20);
        assert_eq!(canvas.history_most(), LEAST_UNDO_BYTES);
    }

    #[test]
    fn a_texture_the_gpu_couldnt_make_reads_as_a_failure_not_as_old_pixels() {
        let Ok(gpu) = Gpu::headless() else { return };
        // a read that leaves its pixels in the buffer kept for the next
        let filled = texture(&gpu.device, "filled", 64, 64, LAYER_FORMAT);
        gpu.queue.write_texture(
            copy_at(&filled, 0, 0),
            &[200; 64 * 64 * 4],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(64 * 4), rows_per_image: Some(64) },
            extent(64, 64),
        );
        assert_eq!(read_texture(&gpu, &filled, 64, 64).unwrap()[0], 200);
        FAILING.with(|f| f.set(Some("empty")));
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let empty = texture(&gpu.device, "empty", 64, 64, LAYER_FORMAT);
        assert!(pollster::block_on(scope.pop()).is_some());
        FAILING.with(|f| f.set(None));
        assert!(read_texture(&gpu, &empty, 64, 64).is_err());
    }

    #[test]
    fn a_smudge_the_gpu_has_no_memory_for_draws_on_and_makes_no_step() {
        use procraft_engine::document::Document;
        use procraft_engine::stroke::Stamp;
        let Ok(gpu) = Gpu::headless() else { return };
        let dot = |x: f32, radius: f32| Stamp::round(procraft_engine::geom::Vec2::new(x, 32.0), radius, 1.0);
        let mut doc = Document::new(64, 64);
        let mut canvas = Canvas::new(&gpu, &doc).unwrap();
        let id = doc.current();
        canvas.begin_stroke(id, StrokeStyle::new(StrokeTool::Paint, [0.0; 3], 1.0));
        canvas.add_stamps(&[dot(20.0, 12.0)]);
        canvas.end_stroke();
        canvas.render(&gpu, &mut doc, None);
        let before = canvas.read_layer(&gpu, id).unwrap();
        let steps = canvas.steps_made();
        let smudge = || StrokeStyle::new(StrokeTool::Smudge, [0.0; 3], 1.0);
        let stamps: Vec<Stamp> = (0..8).map(|i| dot(20.0 + i as f32 * 3.0, 10.0)).collect();
        // refused: frames go on being drawn, the layer as it was, nothing to undo, told once
        FAILING.with(|f| f.set(Some("smudge before")));
        canvas.begin_stroke(id, smudge());
        canvas.add_stamps(&stamps);
        canvas.render(&gpu, &mut doc, None);
        canvas.end_stroke();
        canvas.render(&gpu, &mut doc, None);
        FAILING.with(|f| f.set(None));
        assert_eq!(gpu.errors(), 0);
        assert!(canvas.take_smudge_refused());
        assert!(!canvas.take_smudge_refused());
        assert_eq!(canvas.steps_made(), steps);
        assert_eq!(canvas.read_layer(&gpu, id).unwrap(), before);
        // the next, with room, smudges as ever
        canvas.begin_stroke(id, smudge());
        canvas.add_stamps(&stamps);
        canvas.end_stroke();
        canvas.render(&gpu, &mut doc, None);
        assert_eq!(gpu.errors(), 0);
        assert!(!canvas.take_smudge_refused());
        assert_eq!(canvas.steps_made(), steps + 1);
        assert_ne!(canvas.read_layer(&gpu, id).unwrap(), before);
    }

    /// How far two pictures differ: the most any channel does, and how many channels differ at all.
    fn differ(a: &[u8], b: &[u8]) -> (u8, usize) {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).fold((0, 0), |(most, n), (x, y)| (most.max(x.abs_diff(*y)), n + usize::from(x != y)))
    }

    /// Colour patches as `patched` paints them, worked out here (so that two GPUs start the same):
    /// three soft discs, premultiplied, each over those before.
    fn patches(width: u32, height: u32) -> Vec<u8> {
        let mut px = vec![0.0_f32; (width * height * 4) as usize];
        for (k, color) in [[0.9, 0.1, 0.1], [0.1, 0.3, 0.9], [0.2, 0.8, 0.2]].into_iter().enumerate() {
            let (cx, cy, alpha) = (20.0 + 45.0 * k as f32, 18.0 + 22.0 * k as f32, 0.5 + 0.25 * k as f32);
            for y in 0..height {
                for x in 0..width {
                    let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                    let a = (22.0 - d + 0.5).clamp(0.0, 1.0) * alpha;
                    let i = ((y * width + x) * 4) as usize;
                    for c in 0..3 {
                        px[i + c] = color[c] * a + px[i + c] * (1.0 - a);
                    }
                    px[i + 3] = a + px[i + 3] * (1.0 - a);
                }
            }
        }
        px.iter().map(|v| (v * 255.0).round() as u8).collect()
    }

    /// The layer of colour patches (see `patches`) on `gpu` once `style`'s stroke of `stamps` has
    /// gone over it, a few stamps a frame, its smudge windows held to `most` bytes if given.
    fn stroked(gpu: &Gpu, style: StrokeStyle, stamps: &[Stamp], most: Option<u64>) -> Vec<u8> {
        let mut doc = procraft_engine::document::Document::new(150, 110);
        let mut canvas = Canvas::new(gpu, &doc).unwrap();
        let id = doc.current();
        canvas.upload_layer(gpu, id, &patches(150, 110)).unwrap();
        if let Some(most) = most {
            canvas.smudge_most = most;
        }
        canvas.begin_stroke(id, style);
        for lot in stamps.chunks(4) {
            canvas.add_stamps(lot);
            canvas.render(gpu, &mut doc, None);
        }
        canvas.end_stroke();
        canvas.render(gpu, &mut doc, None);
        assert!(!canvas.take_smudge_refused());
        canvas.read_layer(gpu, id).unwrap()
    }

    /// On an old GPU (no half floats to draw into, no storage buffers: see `Gpu::headless_old`)
    /// every kind of stroke is laid as on a full one, in fragment passes in place of the compute
    /// passes: built up by each rendering's rule, wet paint and its glazes, paint laid in place,
    /// smudges (pulled, blurred) and stamps picking up their own way (made one colour, sharpened,
    /// warped, mixing paint in). Each comes out within a step of 8 bits a channel here and there,
    /// the same whether its windows are roomy or small.
    #[test]
    fn an_old_gpu_lays_every_kind_of_stroke_as_a_full_one_does() {
        use procraft_engine::geom::Vec2;
        use procraft_engine::stroke::{PickUp, Warp, WarpKind};
        let (Ok(full), Ok(old)) = (Gpu::headless(), Gpu::headless_old()) else { return };
        assert!(!old.draws_half_floats() && !old.computes());
        assert_eq!(
            Canvas::new(&old, &procraft_engine::document::Document::new(8, 8)).unwrap().stroke_format(),
            LAYER_FORMAT
        );
        let stamps: Vec<Stamp> = (0..18)
            .map(|i| Stamp {
                time_ms: 20.0 * f64::from(i),
                distance: 7.0 * i as f32,
                angle: 0.3 * i as f32,
                roundness: if i % 2 == 0 { 1.0 } else { 0.5 },
                transfer: 0.5 + 0.03 * i as f32,
                ..Stamp::round(
                    Vec2::new(-4.0 + 9.0 * i as f32, 10.0 + 4.5 * i as f32),
                    if i == 2 { 40.0 } else { 9.0 },
                    0.9,
                )
            })
            .collect();
        let plain = StrokeStyle { hardness: 0.3, ..StrokeStyle::new(StrokeTool::Paint, [0.9, 0.6, 0.1], 0.8) };
        let wet = StrokeStyle {
            wet_pull: Some(0.6),
            load: 0.4,
            dilution: 0.3,
            rendering: Rendering::Gradual,
            ..StrokeStyle::new(StrokeTool::Paint, [0.2, 0.3, 0.8], 1.0)
        };
        let smudge = StrokeStyle::new(StrokeTool::Smudge, [0.0; 3], 1.0);
        let styles = [
            ("over", plain),
            ("strongest", StrokeStyle { rendering: Rendering::Strongest, ..plain }),
            ("gradual", StrokeStyle { rendering: Rendering::Gradual, ..plain }),
            ("capped", StrokeStyle { rendering: Rendering::Capped, ..plain }),
            ("wet", wet),
            (
                "wet, grained, pooling",
                StrokeStyle { wet_edges: 0.5, grain: Some(0), grain_depth: 0.8, grain_scale: 32.0, ..wet },
            ),
            ("laid in place, burnt", StrokeStyle { wet_pull: None, laid_in_place: true, burnt_edges: 0.5, ..wet }),
            ("light glaze", StrokeStyle { rendering: Rendering::Strongest, wet_edges: 0.3, ..wet }),
            ("uniform glaze", StrokeStyle { rendering: Rendering::Capped, ..wet }),
            ("wet, luminance", StrokeStyle { luminance: true, ..wet }),
            ("smudge", smudge),
            ("smudge, pulled", StrokeStyle { pull: 0.5, ..smudge }),
            ("smudge, blurred", StrokeStyle { blur: 0.7, ..smudge }),
        ];
        let mut cases: Vec<(&str, StrokeStyle, Vec<Stamp>)> =
            styles.into_iter().map(|(name, style)| (name, style, stamps.clone())).collect();
        // stamps picking up their own way, as a brush engine's dabs do
        let picking = |pick: PickUp| stamps.iter().map(|s| Stamp { pick_up: Some(pick), ..*s }).collect::<Vec<_>>();
        let paint = PickUp { paint_share: 0.3, paint: Some([0.9, 0.9, 0.1]), here: true, ..PickUp::default() };
        let warp = Warp { kind: WarpKind::Turn, amount: 0.8, shift: [0.0; 2], nearest: false };
        cases.extend([
            ("picking up, mixing paint in", smudge, picking(paint)),
            (
                "picking up behind, made one colour",
                smudge,
                picking(PickUp { dull: Some((0.6, true)), ..PickUp::default() }),
            ),
            (
                "picking up, blurred and sharpened",
                smudge,
                picking(PickUp { blur: 0.5, sharpen: 0.4, here: true, ..PickUp::default() }),
            ),
            ("picking up, turned", smudge, picking(PickUp { warp: Some(warp), here: true, ..PickUp::default() })),
            ("picking up, laid over", smudge, picking(PickUp { over: true, here: true, ..paint })),
        ]);
        for (name, style, stamps) in &cases {
            let on_full = stroked(&full, *style, stamps, None);
            let on_old = stroked(&old, *style, stamps, None);
            let (most, n) = differ(&on_full, &on_old);
            eprintln!("{name}: {most} at most, {n} of {} channels differ", on_full.len());
            assert!(most <= 2, "{name}: {most}");
            // a layer of 150 x 110: windows of at most 8 kB, so each stroke takes many
            let small = |gpu| stroked(gpu, *style, stamps, Some(8 << 10));
            let (most, _) = differ(&small(&full), &small(&old));
            assert!(most <= 2, "{name}: in small windows, {most}");
        }
        assert_eq!(full.errors(), 0);
        assert_eq!(old.errors(), 0);
    }

    /// Wet paint and paint laid in place, a pass's stamps laid in runs at once (each pixel going
    /// through those over it in order), come out pixel for pixel as laid a stamp a dispatch, on a
    /// full GPU and in an old one's fragment passes alike, in roomy windows and small ones; in far
    /// fewer dispatches.
    #[test]
    fn wet_paint_laid_in_runs_comes_out_as_laid_stamp_by_stamp() {
        use procraft_engine::geom::Vec2;
        let (Ok(full), Ok(old)) = (Gpu::headless(), Gpu::headless_old()) else { return };
        // overlapping stamps a few milliseconds apart (many to a pass), turning, of two sizes, a
        // few off the canvas's edge
        let stamps: Vec<Stamp> = (0..48)
            .map(|i| Stamp {
                time_ms: 2.5 * f64::from(i),
                distance: 3.0 * i as f32,
                angle: 0.2 * i as f32,
                roundness: if i % 3 == 0 { 0.6 } else { 1.0 },
                transfer: 0.4 + 0.01 * i as f32,
                ..Stamp::round(
                    Vec2::new(-6.0 + 3.4 * i as f32, 20.0 + 1.7 * i as f32 + 9.0 * (i as f32 * 0.4).sin()),
                    if i % 7 == 3 { 22.0 } else { 11.0 },
                    0.3 + 0.012 * i as f32,
                )
            })
            .collect();
        let wet = StrokeStyle {
            wet_pull: Some(0.6),
            load: 0.4,
            dilution: 0.3,
            hardness: 0.4,
            ..StrokeStyle::new(StrokeTool::Paint, [0.2, 0.3, 0.8], 1.0)
        };
        let grained = StrokeStyle { grain: Some(0), grain_depth: 0.8, grain_scale: 32.0, ..wet };
        let styles = [
            ("wet", wet),
            ("wet, modulated", StrokeStyle { rendering: Rendering::Gradual, ..wet }),
            ("wet, grained, pooling", StrokeStyle { wet_edges: 0.5, ..grained }),
            ("wet, moving grain", StrokeStyle { grain_mode: GrainMode::Moving, ..grained }),
            ("light glaze", StrokeStyle { rendering: Rendering::Strongest, wet_edges: 0.3, ..wet }),
            ("uniform glaze", StrokeStyle { rendering: Rendering::Capped, ..wet }),
            ("wet, luminance", StrokeStyle { luminance: true, ..wet }),
            ("laid in place", StrokeStyle { wet_pull: None, laid_in_place: true, ..wet }),
            ("laid in place, burnt", StrokeStyle { wet_pull: None, laid_in_place: true, burnt_edges: 0.5, ..wet }),
        ];
        let laid = |gpu: &Gpu, style: StrokeStyle, one_by_one: bool, most: Option<u64>| {
            let mut doc = procraft_engine::document::Document::new(150, 110);
            let mut canvas = Canvas::new(gpu, &doc).unwrap();
            let id = doc.current();
            canvas.upload_layer(gpu, id, &patches(150, 110)).unwrap();
            canvas.lay_stamp_by_stamp(one_by_one);
            if let Some(most) = most {
                canvas.smudge_most = most;
            }
            canvas.begin_stroke(id, style);
            for lot in stamps.chunks(12) {
                canvas.add_stamps(lot);
                canvas.render(gpu, &mut doc, None);
            }
            canvas.end_stroke();
            canvas.render(gpu, &mut doc, None);
            assert!(!canvas.take_smudge_refused());
            (canvas.read_layer(gpu, id).unwrap(), canvas.compute_dispatches())
        };
        for (name, style) in styles {
            for gpu in [&full, &old] {
                for most in [None, Some(8 << 10)] {
                    let (runs, fewer) = laid(gpu, style, false, most);
                    let (one_by_one, more) = laid(gpu, style, true, most);
                    let (worst, n) = differ(&runs, &one_by_one);
                    assert!(
                        n == 0,
                        "{name} (old GPU {}, windows {most:?}): {n} channels differ, by {worst} at most",
                        gpu.old
                    );
                    assert_ne!(runs, patches(150, 110), "{name}: painted");
                    if gpu.computes() && most.is_none() {
                        assert!(fewer < more, "{name}: {fewer} dispatches against {more}");
                    }
                }
            }
        }
        assert_eq!(full.errors(), 0);
        assert_eq!(old.errors(), 0);
    }

    /// A pass's stamps are cut into runs that each reach little further together than one by one:
    /// a pass's stamps close together are one run, a pass jumping across the canvas several, each
    /// in order and none left out.
    #[test]
    fn a_pass_is_laid_in_runs_of_stamps_close_together() {
        let at = |x: i32, y: i32| IRect::new(x, y, x + 20, y + 20);
        let close: Vec<(usize, IRect)> = (0..10).map(|k| (k, at(3 * k as i32, 2 * k as i32))).collect();
        assert_eq!(deposit_runs(&close), [(0, 10, IRect::new(0, 0, 47, 38))]);
        // far apart, then back together; an empty one (a stamp of no size) passed over
        let jumping = [(0, at(0, 0)), (1, at(2, 1)), (2, IRect::EMPTY), (3, at(900, 700)), (4, at(903, 701))];
        assert_eq!(deposit_runs(&jumping), [(0, 2, IRect::new(0, 0, 22, 21)), (3, 5, IRect::new(900, 700, 923, 721))]);
        assert!(deposit_runs(&[(0, IRect::EMPTY)]).is_empty());
    }

    /// Stamps laid by their rule come out pixel for pixel the same however the parts of the canvas
    /// they are laid in are cut (each part's list of tiles held to a few words, as a sample stroke of
    /// thousands of big stamps is held to what a list may be), on a full GPU and an old one; the
    /// lists stay within that, and are made once and kept from frame to frame.
    #[test]
    fn stamps_laid_by_their_rule_come_out_alike_however_their_parts_are_cut() {
        use procraft_engine::geom::Vec2;
        let (Ok(full), Ok(old)) = (Gpu::headless(), Gpu::headless_old()) else { return };
        let stamps: Vec<Stamp> = (0..60)
            .map(|i| Stamp {
                transfer: 0.3 + 0.01 * i as f32,
                ..Stamp::round(Vec2::new(20.0 + 21.0 * i as f32, 60.0 + 30.0 * (i as f32 * 0.2).sin()), 40.0, 0.3)
            })
            .collect();
        let plain = StrokeStyle { hardness: 0.3, ..StrokeStyle::new(StrokeTool::Paint, [0.9, 0.6, 0.1], 0.8) };
        for rendering in [Rendering::Gradual, Rendering::Capped] {
            for gpu in [&full, &old] {
                let laid = |most: Option<usize>| {
                    let mut doc = procraft_engine::document::Document::new(1300, 140);
                    let mut canvas = Canvas::new(gpu, &doc).unwrap();
                    let id = doc.current();
                    if let Some(most) = most {
                        canvas.set_rule_list_most(most);
                    }
                    canvas.begin_stroke(id, StrokeStyle { rendering, ..plain });
                    for lot in stamps.chunks(15) {
                        canvas.add_stamps(lot);
                        canvas.render(gpu, &mut doc, None);
                    }
                    let kept = canvas.rule_lists.kept.len() + canvas.fragments.rule_lists.len();
                    canvas.end_stroke();
                    canvas.render(gpu, &mut doc, None);
                    assert!(!canvas.take_work_left_out());
                    (canvas.read_layer(gpu, id).unwrap(), canvas.largest_rule_list(), kept)
                };
                let (whole, longest, kept) = laid(None);
                let (cut, held, _) = laid(Some(700));
                assert_ne!(whole, vec![0; whole.len()], "{rendering:?}: painted");
                assert!(longest > 700 && held <= 700, "{rendering:?}: lists of {longest}, then {held} words");
                assert!(kept <= RULE_LISTS_KEPT, "{rendering:?}: {kept} lists kept");
                let (worst, n) = differ(&whole, &cut);
                assert!(n == 0, "{rendering:?} (old GPU {}): {n} channels differ, by {worst} at most", gpu.old);
            }
        }
        assert_eq!(full.errors(), 0);
        assert_eq!(old.errors(), 0);
    }

    /// Where the list a rule's pass reads can't be made (past the GPU's memory, as on a phone short
    /// of it; the device lost), the frame goes on without that part, nothing panics, the GPU's
    /// error is caught and the work left out said; the next frame with room lays it as ever. A
    /// buffer made with what it holds that can't be made is said, not fatal (wgpu's own way to make
    /// one panicked there, which closed the app as a brush's sample stroke was drawn).
    #[test]
    fn stamps_laid_by_their_rule_go_on_when_their_list_cant_be_made() {
        use procraft_engine::document::Document;
        use procraft_engine::geom::Vec2;
        let Ok(gpu) = Gpu::headless() else { return };
        if !gpu.computes() {
            return;
        }
        let stamps: Vec<Stamp> =
            (0..12).map(|i| Stamp::round(Vec2::new(10.0 + 6.0 * i as f32, 32.0), 9.0, 0.5)).collect();
        let glaze =
            StrokeStyle { rendering: Rendering::Capped, ..StrokeStyle::new(StrokeTool::Paint, [0.1, 0.5, 0.9], 1.0) };
        let laid = |failing: bool| {
            let mut doc = Document::new(96, 64);
            let mut canvas = Canvas::new(&gpu, &doc).unwrap();
            let id = doc.current();
            if failing {
                // a frame without room for the list, the stroke then let go
                FAILING.with(|f| f.set(Some("stamp rule tiles")));
                canvas.begin_stroke(id, glaze);
                canvas.add_stamps(&stamps);
                canvas.render(&gpu, &mut doc, None);
                FAILING.with(|f| f.set(None));
                assert!(canvas.take_work_left_out());
                assert!(!canvas.take_work_left_out(), "said once");
                canvas.cancel_stroke();
                canvas.render(&gpu, &mut doc, None);
            }
            canvas.begin_stroke(id, glaze);
            canvas.add_stamps(&stamps);
            canvas.end_stroke();
            canvas.render(&gpu, &mut doc, None);
            assert!(!canvas.take_work_left_out());
            canvas.read_layer(&gpu, id).unwrap()
        };
        let after = laid(true);
        let roomy = laid(false);
        assert_ne!(roomy, vec![0; roomy.len()], "painted");
        assert_eq!(after, roomy, "laid as ever once there was room");
        assert_eq!(gpu.errors(), 0, "the error was caught, not left to the device");
        // a buffer made with its contents
        FAILING.with(|f| f.set(Some("crop")));
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _empty = buffer_init(&gpu.device, "crop", &[1, 2, 3, 4, 5], wgpu::BufferUsages::UNIFORM);
        assert!(pollster::block_on(scope.pop()).is_some());
        FAILING.with(|f| f.set(None));
        let made = buffer_init(&gpu.device, "crop", &[1, 2, 3, 4, 5], wgpu::BufferUsages::COPY_SRC);
        assert_eq!(made.size(), 8);
        assert_eq!(gpu.errors(), 0);
    }

    /// On an old GPU a stroke builds up in half floats as on a full one, though it shows in 8 bits:
    /// a soft stamp far fainter than an 8-bit step, laid over and over, comes to the strength it
    /// does there (in 8 bits alone it would lay nothing at all), and as smoothly out to its rim
    /// (more so: a frame's stamps go into the half floats together, where a full GPU's blend rounds
    /// each one's, which stalls in bands where the stamps are faintest).
    #[test]
    fn on_an_old_gpu_faint_soft_stamps_build_up_as_in_half_floats() {
        use procraft_engine::document::Document;
        use procraft_engine::geom::Vec2;
        let (Ok(full), Ok(old)) = (Gpu::headless(), Gpu::headless_old()) else { return };
        let built = |gpu: &Gpu, rendering: Rendering| {
            let mut doc = Document::new(96, 96);
            let mut canvas = Canvas::new(gpu, &doc).unwrap();
            let id = doc.current();
            let style =
                StrokeStyle { hardness: 0.0, rendering, ..StrokeStyle::new(StrokeTool::Paint, [0.1, 0.2, 0.7], 1.0) };
            canvas.begin_stroke(id, style);
            for frame in 0..25 {
                let stamps: Vec<Stamp> = (0..16)
                    .map(|i| Stamp::round(Vec2::new(48.0 + 0.05 * (frame * 16 + i) as f32, 48.0), 40.0, 0.0015))
                    .collect();
                canvas.add_stamps(&stamps);
                canvas.render(gpu, &mut doc, None);
            }
            canvas.end_stroke();
            canvas.render(gpu, &mut doc, None);
            canvas.read_layer(gpu, id).unwrap()
        };
        for rendering in [Rendering::BuildUp, Rendering::Gradual] {
            let (on_full, on_old) = (built(&full, rendering), built(&old, rendering));
            let (most, n) = differ(&on_full, &on_old);
            let alpha = |px: &[u8], x: usize, y: usize| px[(y * 96 + x) * 4 + 3];
            let mean =
                on_full.iter().zip(&on_old).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / on_full.len() as f64;
            eprintln!(
                "{rendering:?}: {most} at most ({mean:.3} on average), {n} channels differ; the middle {} (full {})",
                alpha(&on_old, 48, 48),
                alpha(&on_full, 48, 48)
            );
            // 400 stamps of 0.0015 build up to about a third in the middle
            assert!(alpha(&on_old, 48, 48) > 80, "{rendering:?}: {}", alpha(&on_old, 48, 48));
            assert!(alpha(&on_old, 48, 48).abs_diff(alpha(&on_full, 48, 48)) <= 1);
            assert!(mean < 0.5, "{rendering:?}: {mean}");
            // and fall off smoothly: no step from one pixel to the next bigger than on a full GPU's
            let steepest =
                |px: &[u8]| (9..90).map(|y| alpha(px, 65, y - 1).abs_diff(alpha(px, 65, y))).max().unwrap_or(0);
            assert!(steepest(&on_old) <= steepest(&on_full) + 1, "{} {}", steepest(&on_old), steepest(&on_full));
        }
        assert_eq!(old.errors(), 0);
    }

    /// On an old GPU (no float targets: see `Gpu::headless_old`) liquify keeps its field in integers
    /// holding each float's bits, its stamps' sums added up a lot at a time as half floats are: a
    /// layer pushed, twirled, pinched, part rebuilt and the whole eased back shows as on a full GPU,
    /// within a few steps of 8 bits at pushed edges.
    #[test]
    fn on_an_old_gpu_liquify_moves_paint_as_on_a_full_one() {
        let (Ok(full), Ok(old)) = (Gpu::headless(), Gpu::headless_old()) else { return };
        let liquified = |gpu: &Gpu| {
            let mut doc = procraft_engine::document::Document::new(150, 110);
            let mut canvas = Canvas::new(gpu, &doc).unwrap();
            let id = doc.current();
            canvas.upload_layer(gpu, id, &patches(150, 110)).unwrap();
            canvas.begin_transform(id);
            canvas.begin_liquify();
            let stamp =
                |centre: [f32; 2], radius, mode| LiquifyStamp { centre, way: [6.0, 2.0], radius, amount: 0.8, mode };
            let steps = [
                (0..6).map(|i| stamp([30.0 + 6.0 * i as f32, 40.0], 25.0, LiquifyMode::Push)).collect::<Vec<_>>(),
                vec![stamp([90.0, 60.0], 30.0, LiquifyMode::TwirlRight); 3],
                vec![stamp([60.0, 80.0], 20.0, LiquifyMode::Pinch), stamp([110.0, 30.0], 18.0, LiquifyMode::Expand)],
                vec![stamp([40.0, 40.0], 15.0, LiquifyMode::Reconstruct)],
            ];
            for step in &steps {
                canvas.liquify_stamps(step);
                canvas.set_filter(Filter::Liquify { amount: 1.0 });
                canvas.render(gpu, &mut doc, None);
            }
            canvas.liquify_scale(0.7);
            canvas.set_filter(Filter::Liquify { amount: 0.9 });
            canvas.render(gpu, &mut doc, None);
            assert_eq!(gpu.errors(), 0);
            canvas.read_composite(gpu).unwrap()
        };
        let (on_full, on_old) = (liquified(&full), liquified(&old));
        let (most, n) = differ(&on_full, &on_old);
        eprintln!("liquify: {most} at most, {n} of {} channels differ", on_full.len());
        // (where an edge is pushed, the half floats' rounding of the sums shifts it a fraction of a pixel)
        assert!(most <= 6 && n * 100 < on_full.len(), "{most} {n}");
        // and it moved paint
        let mut doc = procraft_engine::document::Document::new(150, 110);
        let mut plain = Canvas::new(&old, &doc).unwrap();
        plain.upload_layer(&old, doc.current(), &patches(150, 110)).unwrap();
        plain.render(&old, &mut doc, None);
        assert_ne!(plain.read_composite(&old).unwrap(), on_old);
    }

    /// A layer of colour patches, `width` by `height`, to smudge and paint over.
    fn patched(gpu: &Gpu, width: u32, height: u32) -> (procraft_engine::document::Document, Canvas) {
        let mut doc = procraft_engine::document::Document::new(width, height);
        let mut canvas = Canvas::new(gpu, &doc).unwrap();
        let id = doc.current();
        for (k, color) in [[0.9, 0.1, 0.1], [0.1, 0.3, 0.9], [0.2, 0.8, 0.2]].into_iter().enumerate() {
            let at = procraft_engine::geom::Vec2::new(20.0 + 45.0 * k as f32, 18.0 + 22.0 * k as f32);
            canvas.begin_stroke(id, StrokeStyle::new(StrokeTool::Paint, color, 0.5 + 0.25 * k as f32));
            canvas.add_stamps(&[Stamp::round(at, 22.0, 1.0)]);
            canvas.end_stroke();
            canvas.render(gpu, &mut doc, None);
        }
        (doc, canvas)
    }

    #[test]
    fn smudges_and_paint_laid_in_place_past_what_a_binding_holds_come_out_as_with_room() {
        use procraft_engine::geom::Vec2;
        let Ok(gpu) = Gpu::headless() else { return };
        // stamps across the canvas, the third wider than a small binding holds; wet paint a pass a
        // stamp (a pass of more is laid as several where it reaches past a binding)
        let stamps: Vec<Stamp> = (0..18)
            .map(|i| Stamp {
                time_ms: 20.0 * f64::from(i),
                distance: 7.0 * i as f32,
                angle: 0.3 * i as f32,
                roundness: if i % 2 == 0 { 1.0 } else { 0.5 },
                transfer: 0.5 + 0.03 * i as f32,
                ..Stamp::round(
                    Vec2::new(-4.0 + 9.0 * i as f32, 10.0 + 4.5 * i as f32),
                    if i == 2 { 40.0 } else { 9.0 },
                    0.9,
                )
            })
            .collect();
        let wet = StrokeStyle {
            wet_pull: Some(0.6),
            load: 0.4,
            dilution: 0.3,
            rendering: Rendering::Gradual,
            ..StrokeStyle::new(StrokeTool::Paint, [0.2, 0.3, 0.8], 1.0)
        };
        let smudge = StrokeStyle::new(StrokeTool::Smudge, [0.0; 3], 1.0);
        let styles = [
            smudge,
            StrokeStyle { blur: 0.7, ..smudge },
            wet,
            StrokeStyle { wet_edges: 0.5, grain: Some(0), grain_depth: 0.8, grain_scale: 32.0, ..wet },
            StrokeStyle { wet_pull: None, laid_in_place: true, burnt_edges: 0.5, ..wet },
            // the Light and Uniform Glazes, shown as far as their own build up
            StrokeStyle { rendering: Rendering::Strongest, wet_edges: 0.3, ..wet },
            StrokeStyle { rendering: Rendering::Capped, ..wet },
        ];
        // a stroke drawn a few stamps a frame, then its layer, and undone
        let drawn = |style: StrokeStyle, most: Option<u64>, big_first: bool| {
            let (mut doc, mut canvas) = patched(&gpu, 150, 110);
            let id = doc.current();
            if let Some(most) = most {
                canvas.smudge_most = most;
            }
            let mut stamps = stamps.clone();
            if big_first {
                stamps.swap(0, 2);
            }
            canvas.begin_stroke(id, style);
            for lot in stamps.chunks(4) {
                canvas.add_stamps(lot);
                canvas.render(&gpu, &mut doc, None);
            }
            canvas.end_stroke();
            canvas.render(&gpu, &mut doc, None);
            assert!(!canvas.take_smudge_refused());
            let done = canvas.read_layer(&gpu, id).unwrap();
            canvas.undo();
            canvas.render(&gpu, &mut doc, None);
            (done, canvas.read_layer(&gpu, id).unwrap())
        };
        // a layer of 150 x 110 takes 84 kB: windows of at most 8 kB (2,048 pixels, 1,024 for paint
        // that keeps both amounts), so each stroke takes many and its widest stamps are cut
        for (k, style) in styles.into_iter().enumerate() {
            for big_first in [false, true] {
                let (roomy, undone) = drawn(style, None, big_first);
                assert_ne!(roomy, undone, "style {k}");
                assert!(drawn(style, Some(8 << 10), big_first) == (roomy, undone), "style {k} {big_first}");
            }
        }
        assert_eq!(gpu.errors(), 0);
    }

    /// Wet paint that keeps what it has laid tile by tile, its work cut into windows close to what a
    /// binding holds, is laid whole, as in roomy ones, and alike where a copy from a texture can put
    /// its rows in a buffer only at multiples of 512 bytes (see `crate::placed`). Cut by its pixels
    /// alone, a window laid in buffers took up to twice what it was cut to, and work cut close to
    /// what a binding holds wasn't laid; laid as it reaches (too big once laid out from a column
    /// copies can start at), a tile's part copied in at once wrote over its neighbours' rows.
    #[test]
    fn wet_paint_cut_close_to_what_a_binding_holds_is_laid_whole_and_alike_where_copies_are_placed() {
        use procraft_engine::geom::Vec2;
        let Ok(gpu) = Gpu::headless() else { return };
        if !gpu.computes() {
            return;
        }
        let (width, height) = (700, 200);
        // every pixel its own colour, opaque
        let picture: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                [(x * 3 % 256) as u8, (y * 5 % 256) as u8, ((x / 7 + y / 3) * 11 % 256) as u8, 255]
            })
            .collect();
        // to and fro across the tiles, stamps of a few sizes
        let stamps: Vec<Stamp> = (0..90)
            .map(|i| {
                let t = i as f32 / 89.0;
                let x = if i < 45 { -10.0 + 1440.0 * t } else { 1430.0 - 1440.0 * t };
                Stamp {
                    time_ms: 15.0 * f64::from(i),
                    distance: 16.0 * i as f32,
                    transfer: 0.5 + 0.004 * i as f32,
                    ..Stamp::round(
                        Vec2::new(x, 100.0 + 60.0 * (i as f32 * 0.37).sin()),
                        [9.0, 13.0, 17.0][i as usize % 3],
                        0.8,
                    )
                }
            })
            .collect();
        let wet = StrokeStyle {
            wet_pull: Some(0.6),
            load: 0.4,
            dilution: 0.3,
            rendering: Rendering::Gradual,
            ..StrokeStyle::new(StrokeTool::Paint, [0.2, 0.3, 0.8], 1.0)
        };
        // keeping how much each pixel has taken; and laid apart, the stroke as laid and how much of
        // its paint shows besides
        let styles = [wet, StrokeStyle { wet_pull: None, laid_in_place: true, burnt_edges: 0.5, ..wet }];
        // the layer once a stroke has gone over it a few stamps a frame, its windows (and what a
        // binding holds) `room` bytes if given
        let drawn = |style: StrokeStyle, room: Option<u64>, placed: bool| {
            gpu.emulate_placed_copies(placed);
            let mut doc = procraft_engine::document::Document::new(width, height);
            let mut canvas = Canvas::new(&gpu, &doc).unwrap();
            let id = doc.current();
            canvas.upload_layer(&gpu, id, &picture).unwrap();
            if let Some(room) = room {
                (canvas.smudge_most, canvas.smudge_room) = (room, room);
            }
            canvas.begin_stroke(id, style);
            for lot in stamps.chunks(3) {
                canvas.add_stamps(lot);
                canvas.render(&gpu, &mut doc, None);
            }
            canvas.end_stroke();
            canvas.render(&gpu, &mut doc, None);
            assert!(!canvas.take_smudge_refused());
            gpu.emulate_placed_copies(false);
            canvas.read_layer(&gpu, id).unwrap()
        };
        // windows and bindings of at most 64 kB: several stamps together, each stamp's own fitting
        const MOST: u64 = 64 << 10;
        for (k, style) in styles.into_iter().enumerate() {
            let roomy = drawn(style, None, false);
            assert_ne!(roomy, picture, "style {k}");
            assert!(drawn(style, Some(MOST), false) == roomy, "style {k}");
            assert!(drawn(style, Some(MOST), true) == roomy, "style {k}, placed");
        }
        assert_eq!(gpu.errors(), 0);
    }

    /// What the shaders' `pooled_over` gives for each of `cs` on this GPU.
    fn pooled_on_gpu(gpu: &Gpu, cs: &[f32]) -> Vec<f32> {
        let inputs: Vec<[f32; 4]> = cs.iter().map(|&c| [c, 0.0, 0.0, 0.0]).collect();
        probe_on_gpu(gpu, "pooled_over(v.x)", &inputs)
    }

    /// What the WGSL expression `expr` gives on this GPU for each of `inputs`, as `v` (a vec4),
    /// with the shaders' blend functions at hand.
    fn probe_on_gpu(gpu: &Gpu, expr: &str, inputs: &[[f32; 4]]) -> Vec<f32> {
        let device = &gpu.device;
        let probe = [
            "@group(0) @binding(0) var<storage, read_write> values: array<vec4<f32>>;",
            "@compute @workgroup_size(64) fn probe(@builtin(global_invocation_id) id: vec3<u32>) {",
            "    if (id.x < arrayLength(&values)) {",
            "        let v = values[id.x];",
            &format!("        values[id.x] = vec4<f32>({expr}, 0.0, 0.0, 0.0);"),
            "    }",
            "}",
        ];
        let source = format!("{}\n{}\n", include_str!("shaders/blend.wgsl"), probe.join("\n"));
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shader probe"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("shader probe"),
            layout: None,
            module: &module,
            entry_point: Some("probe"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let bytes: Vec<u8> = inputs.iter().flatten().flat_map(|c| c.to_le_bytes()).collect();
        let size = bytes.len() as u64;
        let values = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shader probe"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&values, 0, &bytes);
        let read = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shader probe read"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shader probe"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: values.as_entire_binding() }],
        });
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("shader probe") });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups((inputs.len() as u32).div_ceil(64), 1, 1);
        }
        encoder.copy_buffer_to_buffer(&values, 0, &read, 0, size);
        gpu.queue.submit([encoder.finish()]);
        read.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let mapped = read.slice(..).get_mapped_range().unwrap();
        mapped.as_chunks::<16>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
    }

    #[test]
    fn wet_edges_pool_thin_paint_as_far_as_it_goes_not_by_the_rounding_of_a_sine() {
        let Ok(gpu) = Gpu::headless() else { return };
        if !gpu.computes() {
            return eprintln!("skipped: the shader is probed in a compute pass");
        }
        // the scale wet edges give paint showing c: (1 - |sin(x) / x|) / c at x = 4.5c, worked out
        // where it doesn't cancel away (the series for a thin layer)
        let exact = |c: f64| {
            let x = 4.5 * c;
            if c <= 0.0 {
                0.0
            } else if x < 0.1 {
                4.5 * x * (1.0 / 6.0 - x * x / 120.0 + x.powi(4) / 5040.0)
            } else {
                (1.0 - (x.sin() / x).abs()) / c
            }
        };
        let mut cs =
            vec![0.0, 1e-7, 1e-6, 1e-5, 1e-4, 4e-4, 1e-3, 0.004, 0.01, 0.05, 0.11, 0.112, 0.3, 0.698, 0.7, 0.9, 1.0];
        cs.extend((0..=1000).map(|i| i as f32 / 1000.0));
        let got = pooled_on_gpu(&gpu, &cs);
        for (&c, &g) in cs.iter().zip(&got) {
            let want = exact(f64::from(c));
            // the paint's own scale, near enough, and the paint never past full for it
            assert!((f64::from(g) - want).abs() <= 1e-6 + 1e-3 * want, "{c}: {g}, not {want}");
            assert!(g * c <= 1.0 + 1e-5, "{c}: {g}");
        }
    }

    #[test]
    fn a_region_s_paint_goes_into_half_floats_to_the_nearest_and_into_bytes_as_given() {
        // exact ones, the nearest of a value between two, the subnormals, and what's out of range
        assert_eq!([half_bits(0.0), half_bits(1.0), half_bits(0.5), half_bits(0.25)], [0, 0x3c00, 0x3800, 0x3400]);
        assert_eq!(half_bits(1.0 / 3.0), 0x3555);
        assert_eq!([half_bits(-1.0), half_bits(2.0), half_bits(f32::NAN)], [0, 0x3c00, 0]);
        assert_eq!([half_bits(2f32.powi(-24)), half_bits(2f32.powi(-15))], [1, 0x200]);
        // every byte of coverage over every byte's colour: back within half a level
        let back = |h: u16| {
            let (e, m) = (i32::from(h >> 10), f32::from(h & 0x3ff));
            if e == 0 { m * 2f32.powi(-24) } else { (1.0 + m / 1024.0) * 2f32.powi(e - 15) }
        };
        for c in 0..=255_u8 {
            let v = f32::from(c) / 255.0;
            assert!((back(half_bits(v)) - v).abs() <= v * 1e-3 + 1e-7, "{c}");
        }
        let texels = region_texels(STROKE_FORMAT, [1.0, 0.5, 0.0], &[255, 0]);
        let halves: Vec<u16> = texels.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        assert_eq!(halves, [0x3c00, 0x3800, 0, 0x3c00, 0, 0, 0, 0]);
        assert_eq!(region_texels(LAYER_FORMAT, [1.0, 0.5, 0.0], &[255, 102]), [255, 128, 0, 255, 102, 51, 0, 102]);
    }

    #[test]
    fn coverage_divided_by_next_to_nothing_rises_only_as_far_as_the_least_half_float_lets_it() {
        let Ok(gpu) = Gpu::headless() else { return };
        if !gpu.computes() {
            return eprintln!("skipped: the shader is probed in a compute pass");
        }
        // the smallest normal half float
        const LEAST: f32 = 1.0 / 16384.0;
        // coverage, the other amount (a grain, a second), the mode (8 colour dodge, 17 hard mix,
        // 21 divide), and what they come to
        let cases: [(f32, f32, u32, f32); 14] = [
            // divide: faint coverage over nothing rises only as far as the floor lets it, none
            // stays none, stronger coverage is full
            (3.0e-5, 0.0, 21, 3.0e-5 / LEAST),
            (0.0, 0.0, 21, 0.0),
            (0.02, 0.0, 21, 1.0),
            (0.2, 0.4, 21, 0.5),
            // colour dodge the same over all
            (3.0e-5, 1.0, 8, 3.0e-5 / LEAST),
            (0.0, 1.0, 8, 0.0),
            (0.2, 0.6, 8, 0.5),
            // hard mix: none (or next to none) over all stays none; full where vivid light comes
            // to half or more
            (0.0, 1.0, 17, 0.0),
            (1.0e-5, 1.0, 17, 0.0),
            (0.55, 0.5, 17, 1.0),
            (0.45, 0.6, 17, 1.0),
            (0.35, 0.6, 17, 0.0),
            (1.0, 0.0, 17, 1.0),
            (0.9, 0.0, 17, 0.0),
        ];
        let inputs: Vec<[f32; 4]> = cases.iter().map(|&(a, b, mode, _)| [a, b, mode as f32, 0.0]).collect();
        let got = probe_on_gpu(&gpu, "blend_amount(v.x, v.y, u32(v.z))", &inputs);
        for (&(a, b, mode, want), &g) in cases.iter().zip(&got) {
            assert!((g - want).abs() < 1e-3, "mode {mode}: {a} with {b} came to {g}, not {want}");
        }
        // a stroke's second combines by it too
        let second = probe_on_gpu(&gpu, "dual_combine(v.x, v.y, u32(v.z))", &[[1.0e-5, 1.0, 8.0, 0.0]]);
        assert!((second[0] - 1.0e-5 / LEAST).abs() < 1e-3, "{second:?}");
    }

    #[test]
    fn a_stamp_s_grain_raises_faint_coverage_whole_and_a_stroke_s_holds_the_rise_to_what_was_laid() {
        let Ok(gpu) = Gpu::headless() else { return };
        if !gpu.computes() {
            return eprintln!("skipped: the shader is probed in a compute pass");
        }
        // (coverage, grain, depth, mode) through grain_combine: Normal lays the coverage over a
        // grain of a half however faint it is, none stays none, and a falling mode falls
        let combined = probe_on_gpu(
            &gpu,
            "grain_combine(v.x, v.y, v.z, u32(v.w))",
            &[[0.004, 0.5, 1.0, 0.0], [0.0, 0.5, 1.0, 0.0], [0.004, 0.9, 1.0, 8.0], [0.5, 0.5, 1.0, 1.0]],
        );
        let want = [0.004 + 0.5 - 0.002, 0.0, 0.04, 0.25];
        for (g, w) in combined.iter().zip(want) {
            assert!((g - w).abs() < 1e-4, "{combined:?}");
        }
        // (raised, laid) through rise_held: paint laid under a sixty-fourth takes that share of the
        // rise, more takes all of it, none takes none, and a fall is kept
        let full = 0.015_686_275f32;
        let held = probe_on_gpu(
            &gpu,
            "rise_held(v.x, v.y)",
            &[[0.5, 0.004, 0.0, 0.0], [0.5, 0.02, 0.0, 0.0], [0.5, 0.0, 0.0, 0.0], [0.001, 0.004, 0.0, 0.0]],
        );
        let want = [0.004 + 0.004 / full * 0.496, 0.5, 0.0, 0.001];
        for (g, w) in held.iter().zip(want) {
            assert!((g - w).abs() < 1e-4, "{held:?}");
        }
        // a second held the same, but for Normal, which shows it where the first laid nothing
        let dual = probe_on_gpu(&gpu, "dual_rise(v.x, v.y, u32(v.z))", &[[0.5, 0.0, 0.0, 0.0], [0.5, 0.0, 1.0, 0.0]]);
        assert!((dual[0] - 0.5).abs() < 1e-6 && dual[1] == 0.0, "{dual:?}");
    }

    #[test]
    fn wet_edges_where_strokes_cross_stay_the_paint_s_own_colour() {
        use procraft_engine::geom::Vec2;
        let Ok(gpu) = Gpu::headless() else { return };
        let colour = [0.1, 0.5, 0.8];
        let dry = StrokeStyle { wet_edges: 1.0, ..StrokeStyle::new(StrokeTool::Paint, colour, 1.0) };
        // wet paint thinned by its water, as a brush with wet mix laid in place has it
        let wet = StrokeStyle { wet_pull: Some(0.6), load: 0.4, dilution: 0.3, rendering: Rendering::Gradual, ..dry };
        let line = |from: Vec2, to: Vec2, alpha: f32| -> Vec<Stamp> {
            (0..40)
                .map(|i| {
                    let f = i as f32 / 39.0;
                    Stamp {
                        time_ms: 16.0 * f64::from(i),
                        distance: from.distance(to) * f,
                        ..Stamp::round(from.lerp(to, f), 9.0, alpha)
                    }
                })
                .collect()
        };
        for (k, style) in [wet, StrokeStyle { rendering: Rendering::Strongest, ..wet }, dry].into_iter().enumerate() {
            let mut doc = procraft_engine::document::Document::new(120, 120);
            let mut canvas = Canvas::new(&gpu, &doc).unwrap();
            let id = doc.current();
            // across at full, then down, corner to corner and across again lighter, each over the last
            let strokes = [
                (Vec2::new(10.0, 40.0), Vec2::new(110.0, 45.0), 1.0),
                (Vec2::new(40.0, 10.0), Vec2::new(45.0, 110.0), 0.8),
                (Vec2::new(10.0, 10.0), Vec2::new(110.0, 110.0), 0.5),
                (Vec2::new(10.0, 70.0), Vec2::new(110.0, 60.0), 0.3),
            ];
            for (from, to, alpha) in strokes {
                canvas.begin_stroke(id, style);
                for lot in line(from, to, alpha).chunks(5) {
                    canvas.add_stamps(lot);
                    canvas.render(&gpu, &mut doc, None);
                }
                canvas.end_stroke();
                canvas.render(&gpu, &mut doc, None);
            }
            assert_eq!(gpu.errors(), 0);
            // one colour laid over itself: every pixel is it, as far as it shows (premultiplied,
            // give or take the rounding of each laying)
            let pixels = canvas.read_layer(&gpu, id).unwrap();
            let mut painted = 0;
            for (i, px) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let a = f32::from(px[3]) / 255.0;
                painted += usize::from(a > 0.5);
                for c in 0..3 {
                    let want = colour[c] * a;
                    let got = f32::from(px[c]) / 255.0;
                    assert!(
                        (got - want).abs() <= 6.0 / 255.0,
                        "style {k}: pixel ({}, {}) is {px:?}, not the paint's colour at {a}",
                        i % 120,
                        i / 120,
                    );
                }
            }
            assert!(painted > 400, "style {k}: {painted}");
        }
    }

    #[test]
    fn a_smudge_that_runs_out_of_memory_part_way_stops_and_undoes_whole() {
        use procraft_engine::geom::Vec2;
        let Ok(gpu) = Gpu::headless() else { return };
        // (two tiles across: the second where it smudges next)
        let (mut doc, mut canvas) = patched(&gpu, smudge::TILE + 100, 120);
        let id = doc.current();
        let before = canvas.read_layer(&gpu, id).unwrap();
        let steps = canvas.steps_made();
        let dot = |x: f32| Stamp::round(Vec2::new(x, 40.0), 12.0, 1.0);
        canvas.begin_stroke(id, StrokeStyle::new(StrokeTool::Smudge, [0.0; 3], 1.0));
        canvas.add_stamps(&(0..8).map(|i| dot(20.0 + 4.0 * i as f32)).collect::<Vec<_>>());
        canvas.render(&gpu, &mut doc, None);
        let begun = canvas.read_layer(&gpu, id).unwrap();
        assert_ne!(begun, before);
        // the next tiles it reaches can't be made: it lays no more, and says so once
        FAILING.with(|f| f.set(Some("smudge before")));
        let next = smudge::TILE as f32 + 20.0;
        canvas.add_stamps(&(0..8).map(|i| dot(next + 4.0 * i as f32)).collect::<Vec<_>>());
        canvas.render(&gpu, &mut doc, None);
        canvas.end_stroke();
        canvas.render(&gpu, &mut doc, None);
        FAILING.with(|f| f.set(None));
        assert_eq!(gpu.errors(), 0);
        assert!(canvas.take_smudge_refused());
        assert!(!canvas.take_smudge_refused());
        assert_eq!(canvas.read_layer(&gpu, id).unwrap(), begun);
        // what it laid is one step, undone whole
        assert_eq!(canvas.steps_made(), steps + 1);
        canvas.undo();
        canvas.render(&gpu, &mut doc, None);
        assert_eq!(canvas.read_layer(&gpu, id).unwrap(), before);
    }

    #[test]
    fn a_smudge_takes_its_brush_s_smudge_pull() {
        let style = |brush: &Brush| StrokeStyle::for_brush(brush, StrokeTool::Smudge, [0.0; 3], 1.0, false).pull;
        let mut brush = Brush::round_pen();
        // a new brush's
        assert_eq!(style(&brush), 0.75);
        assert_eq!(StrokeStyle::new(StrokeTool::Smudge, [0.0; 3], 1.0).pull, 0.75);
        brush.set_setting("smudge_pull", 0.3);
        assert_eq!(style(&brush), 0.3);
    }

    #[test]
    fn a_stamps_pressure_scales_the_wet_mixes_dilution_and_charge() {
        let style = StrokeStyle {
            dilution: 0.5,
            load: 0.5,
            wet_pull: Some(0.5),
            ..StrokeStyle::new(StrokeTool::Paint, [0.0; 3], 1.0)
        };
        // no dilution at no pressure: the paint goes on whole
        assert_eq!(wet_mixture(&style, 0.0, 1.0, 0.0, 0.0, 1.0).0, 1.0);
        // diluted by half: what it leaves, by 2.4, with no charge
        let (mixed, ..) = wet_mixture(&style, 33.0, 1.0, 0.0, 1.0, 0.0);
        assert!((mixed - 0.5f32.powf(2.4)).abs() < 1e-5);
        // the charge, half run out by 33 px, as far as its curve lets it, goes into the fresh
        // paint with the dilution's; the pull is the brush's to the power 1/8
        let (mixed, pull) = wet_mixture(&style, 33.0, 1.0, 0.0, 1.0, 1.0);
        assert!((mixed - (0.5f32.powf(2.4) + 0.5)).abs() < 1e-5);
        assert!((pull - 0.5f32.powf(0.125)).abs() < 1e-6);
        // at least the attack
        let attacked = StrokeStyle { attack: 0.9, ..style };
        assert!((wet_mixture(&attacked, 1000.0, 1.0, 1.0, 1.0, 0.0).0 - 0.9).abs() < 1e-5);
    }

    #[test]
    fn the_fall_off_runs_the_wet_mixes_paint_out_along_the_stroke() {
        let style = StrokeStyle {
            dilution: 0.5,
            falloff: 0.5,
            wet_pull: Some(0.5),
            ..StrokeStyle::new(StrokeTool::Paint, [0.0; 3], 1.0)
        };
        let diluted = 0.5f32.powf(2.4);
        // whole where the stroke starts, half gone by 33 px, all gone by 264
        assert!((wet_mixture(&style, 0.0, 1.0, 0.0, 1.0, 1.0).0 - diluted).abs() < 1e-5);
        assert!((wet_mixture(&style, 33.0, 1.0, 0.0, 1.0, 1.0).0 - diluted * 0.5).abs() < 1e-5);
        assert!(wet_mixture(&style, 264.0, 1.0, 0.0, 1.0, 1.0).0.abs() < 1e-5);
    }

    #[test]
    fn stamps_laid_by_their_rule_are_listed_in_order_for_each_tile_they_reach() {
        let stamp = |x: f32, y: f32, radius: f32| StampInstance {
            center: [x, y],
            radius,
            roundness: 1.0,
            ..bytemuck::Zeroable::zeroed()
        };
        // one over the first tile, one over the first two across and down, one past the part
        let stamps = [stamp(5.0, 5.0, 2.0), stamp(16.0, 14.0, 3.0), stamp(500.0, 500.0, 2.0)];
        let part = IRect { x0: 0, y0: 0, x1: 40, y1: 20 };
        let t = rule_tiles(&stamps, 7, part, 2).unwrap();
        // the corner, three tiles across (40 px), the rule
        assert_eq!(t[..4], [0, 0, 3, 2]);
        let tile = |i: usize| {
            let (first, count) = (t[4 + 2 * i] as usize, t[5 + 2 * i] as usize);
            t[first..first + count].to_vec()
        };
        // two rows of three tiles: the first two stamps (as the frame's 7th and 8th) in order
        assert_eq!(tile(0), [7, 8]);
        assert_eq!(tile(1), [8]);
        assert!(tile(2).is_empty());
        assert_eq!(tile(3), [8]);
        assert_eq!(tile(4), [8]);
        assert!(tile(5).is_empty());
        // and none reaching the part: nothing to lay
        assert!(rule_tiles(&stamps[2..], 0, part, 1).is_none());
        // the strokes that take their rule this way
        assert_eq!(by_rule(Rendering::Gradual), Some(1));
        assert_eq!(by_rule(Rendering::Capped), Some(2));
        assert_eq!(by_rule(Rendering::BuildUp), None);
        assert_eq!(by_rule(Rendering::Strongest), None);
    }

    #[test]
    fn a_pass_lays_its_stamps_up_to_their_mixture_as_the_grade_says() {
        // the stroke's first pass lays the whole mixture, stamp by stamp
        assert_eq!(final_mixture(0.4, 0.9, 0.0, (0, 4), true), 0.4);
        // later ones ramp up through the pass from the grade's share
        assert_eq!(final_mixture(0.4, 0.9, 0.0, (0, 4), false), 0.0);
        assert!((final_mixture(0.4, 0.9, 0.0, (2, 4), false) - 0.2).abs() < 1e-6);
        assert!((final_mixture(0.4, 0.9, 0.5, (2, 4), false) - 0.3).abs() < 1e-6);
        assert_eq!(final_mixture(0.4, 0.9, 1.0, (0, 4), false), 0.4);
        // neither picking up nor mixing: what it carries, whole
        assert_eq!(final_mixture(0.0, 0.9, 0.0, (1, 4), false), 1.0);
    }

    #[test]
    fn wet_paint_is_laid_a_frame_at_a_time_and_a_preview_a_sample_at_a_time() {
        // a pen's samples (240 a second) within one display frame share a pass on the canvas, and
        // each take their own in a preview
        let times = [1.0, 1.0 + 1000.0 / 240.0, 1.0 + 2000.0 / 240.0, 1.0 + 3000.0 / 240.0];
        assert!(times.iter().all(|&t| wet_pass(t, false) == wet_pass(times[0], false)));
        let preview: Vec<i64> = times.iter().map(|&t| wet_pass(t, true)).collect();
        assert!(preview.windows(2).all(|w| w[0] != w[1]));
        // the next frame's input, the next pass
        assert_ne!(wet_pass(15.0, false), wet_pass(18.0, false));
    }
}

// Playground's browser build: the clock, files and threads, and no waiting on the GPU (patches/procreate.yaml).
#[cfg(target_arch = "wasm32")]
use procraft_engine::playground::{pollster, std};
