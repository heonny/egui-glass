//! Live backdrop: your content is laid out a second time in a twin egui
//! context (same memory, no input events) and rendered off screen without the
//! glass, then used as the backdrop for this frame. Glass therefore refracts
//! everything drawn beneath it, text included, with no frame of lag. The cost
//! is one extra layout and draw of that content per frame.
//!
//! [`LiveBackdrop::run_mirror`] avoids the second layout: it replays what is already
//! painted on some layers, and nothing at all while that stays the same.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use egui::epaint::{ClippedShape, Primitive, TessellationOptions, TextOptions};
use egui::{ClippedPrimitive, Color32, Context, FontDefinitions, Id, LayerId, Rect, Shape, TextureId, Ui, UiBuilder};
use egui_wgpu::{CallbackResources, CallbackTrait, RenderState, ScreenDescriptor};

use crate::mipgen::{MipGen, Pyramid, FORMAT};
use crate::renderer::GlassResources;
use crate::LiveBackdropQuality;

/// Screen mapping of this frame's live backdrop, read by the glass widgets.
#[derive(Clone, Copy)]
pub(crate) struct LiveState {
    pub pass_nr: u64,
    pub screen_rect: Rect,
}

fn state_id() -> Id {
    Id::unique("egui_glass::live")
}

pub(crate) fn live_state(ctx: &Context) -> Option<LiveState> {
    let state: Option<LiveState> = ctx.data(|d| d.get_temp(state_id()));
    state.filter(|s| s.pass_nr == ctx.cumulative_pass_nr())
}

fn set_live_state(ctx: &Context) {
    let state = LiveState { pass_nr: ctx.cumulative_pass_nr(), screen_rect: ctx.viewport_rect() };
    ctx.data_mut(|d| d.insert_temp(state_id(), state));
}

/// Renders content off screen so glass can refract it. Cheap to clone.
#[derive(Clone)]
pub struct LiveBackdrop {
    twin: Context,
    pending_fonts: Arc<Mutex<Option<FontDefinitions>>>,
    pending_textures: Arc<PendingTextures>,
    rendered: Rendered,
}

/// The mirror rendered into the off-screen copy last, if the copy shows one.
type Rendered = Arc<Mutex<Option<RenderedMirror>>>;

struct RenderedMirror {
    mirror: Mirror,
    size: [u32; 2],
    /// Set once the GPU has drawn it. Until then the copy may never be: egui can discard a pass
    /// before its callbacks run, and egui-wgpu drops the commands of a frame after they ran when
    /// the window has no surface to present to, for example while it is covered.
    drawn: Arc<AtomicBool>,
}

/// Records what is being rendered into the copy. Returns the flag to set once it is drawn.
fn record(rendered: &mut Option<RenderedMirror>, mirror: Mirror, size: [u32; 2]) -> Arc<AtomicBool> {
    // The same may be rendered again before the GPU is done with it. Whichever frame is drawn
    // first will do, so they share the flag.
    let drawn = match rendered.take() {
        Some(last) if last.size == size && last.mirror == mirror => last.drawn,
        _ => Arc::default(),
    };
    *rendered = Some(RenderedMirror { mirror, size, drawn: drawn.clone() });
    drawn
}

/// Everything a mirrored copy depends on: equal mirrors give equal pixels.
#[derive(PartialEq)]
struct Mirror {
    shapes: Vec<ClippedShape>,
    screen_rect: Rect,
    pixels_per_point: f32,
    tessellation_options: TessellationOptions,
    text_options: TextOptions,
    clear: Color32,
    quality: LiveBackdropQuality,
}

/// Twin texture updates waiting for the next off-screen render. egui sends each font-atlas
/// change only once, so a frame whose paint callback never runs must not lose them.
#[derive(Default)]
struct PendingTextures(Mutex<egui::TexturesDelta>);

impl PendingTextures {
    fn take(&self) -> egui::TexturesDelta {
        std::mem::take(&mut *self.0.lock().expect("texture update lock poisoned"))
    }
}

impl Drop for PendingTextures {
    /// Nothing can apply them once every live backdrop clone and pending callback is gone, and epaint
    /// panics in debug builds when unapplied deltas are dropped.
    fn drop(&mut self) {
        self.0.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
    }
}

impl LiveBackdrop {
    /// `fonts` should match what the app installed with `Context::set_fonts`,
    /// so the twin lays text out identically. Create it before [`crate::set_backdrop`]
    /// and before registering images with [`crate::register_native_texture`], so the
    /// off-screen pass can draw them too.
    /// Create one live backdrop per renderer; clones share its off-screen context.
    ///
    /// # Panics
    ///
    /// Panics if [`crate::init`] has not been called on this renderer.
    pub fn new(render_state: &RenderState, fonts: Option<FontDefinitions>) -> Self {
        Self::new_in(render_state, &mut render_state.renderer.write(), fonts)
    }

    pub(crate) fn new_in(render_state: &RenderState, renderer: &mut egui_wgpu::Renderer, fonts: Option<FontDefinitions>) -> Self {
        let twin = Context::default();
        let mipgen = renderer
            .callback_resources
            .get::<GlassResources>()
            .map(|g| g.mipgen.clone())
            .expect("egui_glass::init must be called before LiveBackdrop::new");
        let resources = LiveResources::new(&render_state.device, mipgen);
        renderer.callback_resources.insert(resources);
        Self { twin, pending_fonts: Arc::new(Mutex::new(fonts)), pending_textures: Arc::default(), rendered: Arc::default() }
    }

    /// Updates the off-screen fonts to match the main egui context.
    pub fn set_fonts(&self, fonts: FontDefinitions) {
        *self.pending_fonts.lock().expect("font update lock poisoned") = Some(fonts);
    }

    /// Shows `add_contents` in `ui` as usual and, this frame only, makes an
    /// off-screen copy of it the backdrop of every glass surface. Draw your
    /// glass outside of `add_contents` (floating areas, later widgets).
    ///
    /// The closure runs for both visible and off-screen layout, potentially more
    /// often if egui requests another pass. Keep non-UI side effects outside it:
    /// do not advance simulations, write files, or send requests on each call.
    /// This adds an extra layout/render and mipmap generation to each frame.
    pub fn run(&self, ui: &mut Ui, clear: Color32, add_contents: impl FnMut(&mut Ui)) {
        self.run_with_quality(ui, clear, LiveBackdropQuality::Full, add_contents);
    }

    /// Like [`Self::run`], with an explicit off-screen resolution for this frame.
    /// Lower quality reduces rasterization and mipmap work, not the extra UI layout.
    /// The visible page, input coordinates and glass geometry remain full resolution.
    /// Quality may change between frames; target textures are reused while sizes match.
    pub fn run_with_quality(&self, ui: &mut Ui, clear: Color32, quality: LiveBackdropQuality, mut add_contents: impl FnMut(&mut Ui)) {
        let ctx = ui.ctx().clone();
        let slot = ui.painter().add(Shape::Noop);
        add_contents(ui);

        // Twin pass: identical ui id and rect.
        let (id, rect, clip, layer, layout) = (ui.scope_id(), ui.max_rect(), ui.clip_rect(), ui.layer_id(), *ui.layout());
        let (shapes, pixels_per_point) = self.run_twin(&ctx, |twin| {
            let mut ui = Ui::new(twin.clone(), id, UiBuilder::new().layer_id(layer).max_rect(rect).layout(layout));
            ui.set_clip_rect(clip);
            add_contents(&mut ui);
        });
        let primitives = self.twin.tessellate(shapes, pixels_per_point);

        let frame = FrameData { primitives, clear, quality, mirror: None };
        ui.painter().set(slot, self.render_callback(rect, frame));
        set_live_state(&ctx);
    }

    /// Makes an off-screen copy of everything painted so far on `layers` the backdrop of every
    /// glass surface painted after this call in this frame. Layers are copied in the given order,
    /// bottom first, over `clear`.
    ///
    /// Unlike [`Self::run`] this does not lay the content out again, so its code runs once. That
    /// suits content with its own state and input handling, such as a canvas. While the layers
    /// and the settings stay the same, the copy of an earlier frame is reused and costs neither
    /// tessellation nor off-screen drawing.
    ///
    /// Text is drawn with the fonts given to [`Self::new`] or [`Self::set_fonts`], which must match
    /// the app's. Images appear if they are registered with [`crate::register_native_texture`];
    /// because their pixels can change unnoticed, a copy with such images is not reused. Other
    /// images and paint callbacks, glass included, are left out.
    pub fn run_mirror(&self, ctx: &Context, layers: &[LayerId], clear: Color32, quality: LiveBackdropQuality) {
        let screen_rect = ctx.viewport_rect();
        let mirror = Mirror {
            shapes: painted_shapes(ctx, layers),
            screen_rect,
            pixels_per_point: ctx.pixels_per_point(),
            tessellation_options: ctx.options(|options| options.tessellation_options),
            text_options: ctx.global_style().visuals.text_options,
            clear,
            quality,
        };
        let fonts_changed = self.pending_fonts.lock().expect("font update lock poisoned").is_some();
        let reusable = !fonts_changed
            && self.rendered.lock().expect("mirror lock poisoned").as_ref()
                .is_some_and(|last| last.drawn.load(Ordering::Relaxed) && last.mirror == mirror);
        let callback = if reusable {
            let reuse = ReuseCallback { quality, rendered: self.rendered.clone() };
            Shape::Callback(egui_wgpu::Callback::new_paint_callback(screen_rect, reuse))
        } else {
            let mut shapes = Vec::new();
            let (_, pixels_per_point) = self.run_twin(ctx, |twin| {
                shapes = mirror.shapes.iter().map(|clipped| ClippedShape {
                    clip_rect: clipped.clip_rect,
                    shape: replay(twin, &clipped.shape),
                    transform_after_tessellation: clipped.transform_after_tessellation,
                }).collect();
            });
            let primitives = self.twin.tessellate(shapes, pixels_per_point);
            self.render_callback(screen_rect, FrameData { primitives, clear, quality, mirror: Some(mirror) })
        };
        // It paints nothing, but has to be prepared before the glass: the background comes first.
        ctx.layer_painter(LayerId::background()).add(callback);
        set_live_state(ctx);
    }

    /// Runs a frame of the twin context with the app's memory and input, but without events.
    /// Returns its shapes and pixels per point; texture updates are kept for the next render.
    fn run_twin(&self, ctx: &Context, mut run: impl FnMut(&Context)) -> (Vec<ClippedShape>, f32) {
        let mut input = ctx.input(|i| i.raw.clone());
        input.events.clear();
        input.dropped_files.clear();
        input.hovered_files.clear();
        self.twin.memory_mut(|m| *m = ctx.memory(|m| m.clone()));
        // Copying main memory erases the twin's queued font update; install it afterwards.
        if let Some(fonts) = self.pending_fonts.lock().expect("font update lock poisoned").take() {
            self.twin.set_fonts(fonts);
            *self.rendered.lock().expect("mirror lock poisoned") = None;
        }
        let output = self.twin.run_ui(input, |root| run(root.ctx()));
        self.pending_textures.0.lock().expect("texture update lock poisoned").append(output.textures_delta);
        (output.shapes, output.pixels_per_point)
    }

    fn render_callback(&self, rect: Rect, frame: FrameData) -> Shape {
        let callback = LiveCallback { frame: Mutex::new(Some(frame)), textures: self.pending_textures.clone(), rendered: self.rendered.clone() };
        Shape::Callback(egui_wgpu::Callback::new_paint_callback(rect, callback))
    }
}

/// What is painted on `layers` so far, placed as egui will place it at the end of the pass.
/// Paint callbacks are skipped: the copy cannot show them, and they are new objects every frame,
/// so two frames would never compare equal.
fn painted_shapes(ctx: &Context, layers: &[LayerId]) -> Vec<ClippedShape> {
    let layers: Vec<_> = layers.iter().map(|layer| (*layer, ctx.layer_transform_to_global(*layer))).collect();
    ctx.graphics(|graphics| {
        let mut shapes = Vec::new();
        for (layer, to_global) in layers {
            let painted = graphics.get(layer).into_iter().flat_map(|list| list.all_entries());
            for clipped in painted.filter(|clipped| !matches!(clipped.shape, Shape::Callback(_))) {
                let mut clipped = clipped.clone();
                if let Some(to_global) = to_global {
                    clipped.transform(to_global);
                }
                shapes.push(clipped);
            }
        }
        shapes
    })
}

/// A shape of the app's context made drawable with the twin's textures.
fn replay(twin: &Context, shape: &Shape) -> Shape {
    match shape {
        Shape::Vec(shapes) => Shape::Vec(shapes.iter().map(|shape| replay(twin, shape)).collect()),
        Shape::Text(text) => {
            let mut text = text.clone();
            let twin_galley = twin.fonts_mut(|fonts| fonts.layout_job((*text.galley.job).clone()));
            use_glyphs_of(&twin_galley, Arc::make_mut(&mut text.galley));
            Shape::Text(text)
        }
        Shape::Callback(_) => Shape::Noop,
        // Textures loaded into the app's context are unknown to the twin, except for the font atlas.
        shape if matches!(shape.texture_id(), TextureId::Managed(id) if id != 0) => Shape::Noop,
        shape => shape.clone(),
    }
}

/// Points the glyphs of `galley` to where the twin's font atlas has them. Everything else stays:
/// the galley may have been scaled or given a text selection after its layout.
fn use_glyphs_of(twin_galley: &egui::Galley, galley: &mut egui::Galley) {
    for (placed, twin_placed) in galley.rows.iter_mut().zip(&twin_galley.rows) {
        let (visuals, twin_visuals) = (&mut Arc::make_mut(&mut placed.row).visuals, &twin_placed.row.visuals);
        let glyphs = &mut visuals.mesh.vertices[visuals.glyph_vertex_range.clone()];
        let twin_glyphs = &twin_visuals.mesh.vertices[twin_visuals.glyph_vertex_range.clone()];
        for (vertex, twin_vertex) in glyphs.iter_mut().zip(twin_glyphs) {
            vertex.uv = twin_vertex.uv;
        }
    }
}

struct FrameData {
    primitives: Vec<ClippedPrimitive>,
    clear: Color32,
    quality: LiveBackdropQuality,
    /// What `primitives` were made from, if it was a mirror.
    mirror: Option<Mirror>,
}

struct LiveCallback {
    frame: Mutex<Option<FrameData>>,
    textures: Arc<PendingTextures>,
    rendered: Rendered,
}

impl CallbackTrait for LiveCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(frame) = self.frame.lock().ok().and_then(|mut f| f.take()) else { return Vec::new() };
        let Some(res) = resources.get_mut::<LiveResources>() else { return Vec::new() };
        let mut frame = frame;
        // Native textures live in the app's renderer under different ids; remap the ones we know.
        // The others must go: their ids can belong to another image here.
        frame.primitives.retain_mut(|primitive| {
            let Primitive::Mesh(mesh) = &mut primitive.primitive else { return true };
            if matches!(mesh.texture_id, TextureId::Managed(_)) {
                return true;
            }
            let Some(id) = res.texture_map.get(&mesh.texture_id) else { return false };
            mesh.texture_id = *id;
            frame.mirror = None; // the image can change without its id changing
            true
        });
        let mut textures = self.textures.take();
        // Hash order is fine: each id's deltas stay in order and ids are independent.
        for (id, deltas) in &textures.set {
            for delta in deltas {
                res.renderer.update_texture(device, queue, *id, delta);
            }
        }
        if screen.size_in_pixels.contains(&0) {
            free_textures(&mut res.renderer, &mut textures);
            return Vec::new();
        }
        let scaled_screen = frame.quality.screen(screen);
        let [w, h] = scaled_screen.size_in_pixels;
        res.ensure_target(device, w, h);
        let target = res.target.as_ref().expect("target created above");
        let mipgen = res.mipgen.clone();

        // Keep the original projection: rounding odd target sizes must not shift the page.
        let commands = res.renderer.update_buffers(device, queue, encoder, &frame.primitives, screen);
        let clip_scale = egui::vec2(
            w as f32 / screen.size_in_pixels[0] as f32,
            h as f32 / screen.size_in_pixels[1] as f32,
        ) / frame.quality.scale();
        for primitive in &mut frame.primitives {
            primitive.clip_rect = Rect::from_min_max(
                (primitive.clip_rect.min.to_vec2() * clip_scale).to_pos2(),
                (primitive.clip_rect.max.to_vec2() * clip_scale).to_pos2(),
            );
        }
        {
            let clear = egui::Rgba::from(frame.clear);
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui_glass_live"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target.mip_views[0],
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color { r: clear.r() as f64, g: clear.g() as f64, b: clear.b() as f64, a: 1.0 }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            res.renderer.render(&mut pass, &frame.primitives, &scaled_screen);
        }
        free_textures(&mut res.renderer, &mut textures);
        mipgen.generate(encoder, target);
        let mut rendered = self.rendered.lock().expect("mirror lock poisoned");
        if let Some(mirror) = frame.mirror {
            let drawn = record(&mut rendered, mirror, [w, h]);
            encoder.on_submitted_work_done(move || drawn.store(true, Ordering::Relaxed));
        } else {
            *rendered = None;
        }
        bind_copy(resources, frame.quality);
        commands
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, _pass: &mut wgpu::RenderPass<'static>, _resources: &CallbackResources) {}
}

/// Keeps the copy rendered in an earlier frame as the backdrop.
struct ReuseCallback {
    quality: LiveBackdropQuality,
    rendered: Rendered,
}

impl CallbackTrait for ReuseCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        // The surface can change size before egui hears of it: render again in the next frame.
        let size = self.quality.screen(screen).size_in_pixels;
        let target = resources.get::<LiveResources>().and_then(|res| res.target.as_ref());
        if target.is_none_or(|target| target.size != size) {
            *self.rendered.lock().expect("mirror lock poisoned") = None;
        }
        bind_copy(resources, self.quality);
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, _pass: &mut wgpu::RenderPass<'static>, _resources: &CallbackResources) {}
}

/// Makes the off-screen copy the backdrop of the glass prepared after this call.
fn bind_copy(resources: &mut CallbackResources, quality: LiveBackdropQuality) {
    let Some(res) = resources.get_mut::<LiveResources>() else { return };
    let Some(target) = &res.target else { return };
    let (sample_view, mips) = (target.sample_view.clone(), target.mip_levels());
    let pass_nr = res.pass_counter;
    res.pass_counter += 1;
    if let Some(glass) = resources.get_mut::<GlassResources>() {
        glass.set_live_backdrop(sample_view, mips, pass_nr, quality.scale());
    }
}

/// Frees after painting, as egui requires, and marks the delta as handled.
fn free_textures(renderer: &mut egui_wgpu::Renderer, textures: &mut egui::TexturesDelta) {
    for id in &textures.free {
        renderer.free_texture(id);
    }
    textures.clear();
}

pub(crate) struct LiveResources {
    renderer: egui_wgpu::Renderer,
    /// App renderer texture id -> id of the same texture in the twin renderer.
    texture_map: HashMap<egui::TextureId, egui::TextureId>,
    mipgen: std::sync::Arc<MipGen>,
    target: Option<Pyramid>,
    /// Counts live frames; glass resources use it to know the live view is current.
    pass_counter: u64,
}

impl LiveResources {
    fn new(device: &wgpu::Device, mipgen: std::sync::Arc<MipGen>) -> Self {
        let renderer = egui_wgpu::Renderer::new(device, FORMAT, egui_wgpu::RendererOptions::default());
        Self { renderer, texture_map: HashMap::new(), mipgen, target: None, pass_counter: 0 }
    }

    /// Mirrors a native texture of the app's renderer (`app_id`) into the twin renderer.
    pub(crate) fn register_native_texture(&mut self, device: &wgpu::Device, view: &wgpu::TextureView, app_id: egui::TextureId) {
        let id = self.renderer.register_native_texture(device, view, wgpu::FilterMode::Linear);
        self.texture_map.insert(app_id, id);
    }

    pub(crate) fn free_texture(&mut self, app_id: &egui::TextureId) {
        if let Some(id) = self.texture_map.remove(app_id) {
            self.renderer.free_texture(&id);
        }
    }

    fn ensure_target(&mut self, device: &wgpu::Device, w: u32, h: u32) {
        if self.target.as_ref().is_some_and(|t| t.size == [w, h]) {
            return;
        }
        self.target = Some(self.mipgen.create(device, w, h, wgpu::TextureUsages::empty()));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    pub fn contains_texture(renderer: &egui_wgpu::Renderer, id: egui::TextureId) -> bool {
        let resources = renderer.callback_resources.get::<super::LiveResources>().unwrap();
        resources.texture_map.get(&id).is_some_and(|mapped| resources.renderer.texture(mapped).is_some())
    }

    /// How many passes the off-screen context has run.
    pub fn twin_passes(live: &super::LiveBackdrop) -> u64 {
        live.twin.cumulative_pass_nr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(clear: Color32) -> Mirror {
        Mirror {
            shapes: Vec::new(),
            screen_rect: Rect::ZERO,
            pixels_per_point: 1.0,
            tessellation_options: Default::default(),
            text_options: Default::default(),
            clear,
            quality: LiveBackdropQuality::Full,
        }
    }

    #[test]
    fn a_drawn_frame_vouches_only_for_the_copy_it_drew() {
        let size = [8, 8];
        let mut rendered = None;
        let first = record(&mut rendered, mirror(Color32::RED), size);
        let again = record(&mut rendered, mirror(Color32::RED), size);
        first.store(true, Ordering::Relaxed);
        assert!(again.load(Ordering::Relaxed), "the same copy, rendered again before the GPU was done");

        let resized = record(&mut rendered, mirror(Color32::RED), [9, 8]);
        assert!(!resized.load(Ordering::Relaxed), "a new size is a new texture");
        let other = record(&mut rendered, mirror(Color32::BLUE), size);
        let back = record(&mut rendered, mirror(Color32::RED), size);
        other.store(true, Ordering::Relaxed);
        assert!(!back.load(Ordering::Relaxed), "the other copy was drawn over it");
    }
}
