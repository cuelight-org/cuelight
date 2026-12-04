//! The resolved layers drawn with `vello_gpu`, the renderer vello is
//! moving to, beside the classic one, so the two can be compared frame
//! for frame (#293). Offscreen and at the show's own size only: what a
//! comparison needs, not yet what a player needs.

use super::{
    background_color, bez_path, blend_mode, gradient_brush, ImageCache, RenderError, RgbaFrame,
};
use crate::engine::{Engine, ResolvedLayer, ResolvedShape};
use cuelight_core::Error;
use std::collections::HashSet;
use vello::kurbo::{Affine, Circle, Join, Rect, Shape, Stroke};
use vello::peniko::{Brush, Color, Extend, ImageAlphaType, ImageQuality};
use vello::wgpu;
use vello_gpu::{
    Image, ImageSource, PaintType, TextureBindings, TextureId, TextureRegion, Tint, TintMode,
};

/// How finely curves are flattened where `vello_gpu` takes a path for a
/// shape, as the classic renderer does internally.
const TOLERANCE: f64 = 0.1;

/// Renders an engine's frames offscreen with `vello_gpu`, at the show's
/// own size, read back as RGBA8: [`super::Renderer::render_to_rgba`] for
/// the other renderer.
pub struct GpuRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::AdapterInfo,
    /// The image cache the classic renderer keeps, reused for what it
    /// prepares (downscaled images, sheet cells, text rasters, fonts).
    images: ImageCache,
    /// A texture for each of the prepared pixels drawn so far, bound under
    /// the id of the blob they came from.
    textures: TextureBindings,
    /// The blobs that have a texture.
    uploaded: HashSet<u64>,
    target: Option<Target>,
}

/// What a frame of one size is drawn into and read back from.
struct Target {
    size: [u16; 2],
    renderer: vello_gpu::Renderer,
    resources: vello_gpu::Resources,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    depth: wgpu::TextureView,
    buffer: wgpu::Buffer,
    bytes_per_row: u32,
}

impl GpuRenderer {
    /// A renderer on the first adapter there is.
    pub fn new() -> Result<Self, RenderError> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|_| RenderError::NoAdapter)?;
        let info = adapter.get_info();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| RenderError::Device(e.to_string()))?;
        Ok(Self {
            device,
            queue,
            adapter: info,
            images: ImageCache::new(),
            textures: TextureBindings::new(),
            uploaded: HashSet::new(),
            target: None,
        })
    }

    pub fn adapter(&self) -> &wgpu::AdapterInfo {
        &self.adapter
    }

    /// The engine's current frame at the show's size, its output mode
    /// applied after reading back, as the classic offscreen renderer does.
    pub fn render_to_rgba(&mut self, engine: &Engine) -> Result<RgbaFrame, RenderError> {
        let show = engine.show().ok_or(Error::NoShow)?;
        let size = show.size.map(|n| u16::try_from(n).unwrap_or(u16::MAX));
        let items = engine.resolved_layers()?;
        if self.target.as_ref().is_none_or(|t| t.size != size) {
            self.target = Some(Target::new(&self.device, &self.queue, size));
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cuelight-gpu"),
            });
        let mut scene = vello_gpu::Scene::new(size[0], size[1]);
        let background = background_color(engine);
        // The background, as the classic renderer's base color.
        scene.set_paint(background);
        scene.fill_rect(&Rect::new(0.0, 0.0, f64::from(size[0]), f64::from(size[1])));
        let Some(target) = self.target.as_mut() else {
            return Err(RenderError::Unrenderable("no target".to_owned()));
        };
        let mut draw = Draw {
            engine,
            images: &mut self.images,
            textures: &mut self.textures,
            uploaded: &mut self.uploaded,
            device: &self.device,
            queue: &self.queue,
            resources: &mut target.resources,
        };
        // Blended items, a run of them at a time, go into groups by overlap
        // (see `Group`); everything else is drawn as it comes.
        let mut run: Vec<(ResolvedLayer, Rect)> = Vec::new();
        for item in items {
            match groupable(&item) {
                Some(area) => run.push((item, area)),
                None => {
                    draw.run(&mut scene, std::mem::take(&mut run));
                    draw.item(&mut scene, item);
                }
            }
        }
        draw.run(&mut scene, run);
        target
            .renderer
            .render(
                &scene,
                &mut target.resources,
                &mut encoder,
                vello_gpu::RenderTarget {
                    view: &target.view,
                    depth_view: Some(&target.depth),
                },
                &self.textures,
                vello_gpu::RenderOptions::default(),
            )
            .map_err(|e| RenderError::Vello(format!("{e:?}")))?;
        let mut frame = target.read_back(&self.device, &self.queue, encoder)?;
        engine.output().apply(&mut frame.pixels);
        Ok(frame)
    }
}

impl Target {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, size: [u16; 2]) -> Self {
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let (renderer, resources) = vello_gpu::Renderer::new(
            device,
            queue,
            &vello_gpu::RenderTargetConfig {
                format,
                width: size[0],
                height: size[1],
            },
        );
        let extent = wgpu::Extent3d {
            width: u32::from(size[0]),
            height: u32::from(size[1]),
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cuelight-gpu-target"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let depth = renderer.create_depth_texture_view(&vello_gpu::RenderSize {
            width: size[0],
            height: size[1],
        });
        let bytes_per_row =
            (u32::from(size[0]) * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cuelight-gpu-readback"),
            size: u64::from(bytes_per_row) * u64::from(size[1]),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            size,
            renderer,
            resources,
            texture,
            view,
            depth,
            buffer,
            bytes_per_row,
        }
    }

    fn read_back(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut encoder: wgpu::CommandEncoder,
    ) -> Result<RgbaFrame, RenderError> {
        let [width, height] = self.size.map(u32::from);
        encoder.copy_texture_to_buffer(
            self.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.bytes_per_row),
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = self.buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| RenderError::Readback(format!("{e:?}")))?;
        rx.recv()
            .map_err(|e| RenderError::Readback(e.to_string()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let mapped = slice
            .get_mapped_range()
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height {
            let start = (row * self.bytes_per_row) as usize;
            let line = mapped
                .get(start..start + (width * 4) as usize)
                .ok_or_else(|| RenderError::Readback("the frame came back short".to_owned()))?;
            pixels.extend_from_slice(line);
        }
        drop(mapped);
        self.buffer.unmap();
        Ok(RgbaFrame {
            width,
            height,
            pixels,
        })
    }
}

/// One frame being drawn: where its images come from and go.
struct Draw<'a> {
    engine: &'a Engine,
    images: &'a mut ImageCache,
    textures: &'a mut TextureBindings,
    uploaded: &'a mut HashSet<u64>,
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    resources: &'a mut vello_gpu::Resources,
}

impl Draw<'_> {
    /// Draw a run of blended items in groups: each goes into the first
    /// group of its blend mode after the last one holding anything it
    /// overlaps, so what overlaps keeps its order and the rest shares a
    /// layer. Added items may pass each other, since adding does not care
    /// about order.
    fn run(&mut self, scene: &mut vello_gpu::Scene, run: Vec<(ResolvedLayer, Rect)>) {
        let touches = |a: Rect, b: &Rect| a.intersect(*b).area() > 0.0;
        let mut groups: Vec<Group> = Vec::new();
        for (mut item, area) in run {
            let blend = item.blend;
            // Adding is the same whatever the order, so an added item only
            // waits for what it overlaps of other blends. It still needs a
            // group of its own where it overlaps, to be added twice.
            let after = groups
                .iter()
                .rposition(|g| {
                    !(blend == cuelight_core::Blend::Add && g.blend == blend)
                        && g.areas.iter().any(|b| touches(area, b))
                })
                .map_or(0, |i| i + 1);
            item.blend = cuelight_core::Blend::Normal;
            let fits = |g: &Group| g.blend == blend && !g.areas.iter().any(|b| touches(area, b));
            match groups.iter_mut().skip(after).find(|g| fits(g)) {
                Some(group) => {
                    group.areas.push(area);
                    group.items.push(item);
                }
                None => groups.push(Group {
                    blend,
                    areas: vec![area],
                    items: vec![item],
                }),
            }
        }
        for group in groups {
            scene.reset_transform();
            scene.set_blend_mode(vello::peniko::BlendMode::default());
            scene.push_layer(None, blend_mode(group.blend), None, None, None);
            for item in group.items {
                self.item(scene, item);
            }
            scene.reset_transform();
            scene.pop_layer();
        }
    }

    /// The texture of prepared pixels, made the first time they are
    /// drawn. `vello_gpu` samples it as it is, so the pixels go in with
    /// their color already multiplied by their alpha.
    fn image(&mut self, data: &vello::peniko::ImageData) -> TextureId {
        let key = data.data.id();
        let id = TextureId(key);
        if !self.uploaded.insert(key) {
            return id;
        }
        let mut pixels = data.data.data().to_vec();
        if data.alpha_type == ImageAlphaType::Alpha {
            for [r, g, b, a] in pixels.as_chunks_mut::<4>().0 {
                let a = u16::from(*a);
                for c in [r, g, b] {
                    *c = ((u16::from(*c) * a + 127) / 255) as u8;
                }
            }
        }
        let size = wgpu::Extent3d {
            width: data.width.max(1),
            height: data.height.max(1),
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cuelight-gpu-image"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        if data.width > 0 && data.height > 0 {
            self.queue.write_texture(
                texture.as_image_copy(),
                &pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(data.width * 4),
                    rows_per_image: None,
                },
                size,
            );
        }
        self.textures.insert(
            id,
            texture.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        id
    }

    fn item(&mut self, scene: &mut vello_gpu::Scene, layer: ResolvedLayer) {
        let [r, g, b, a] = layer.color;
        let alpha = (f64::from(a) / 255.0 * layer.opacity).clamp(0.0, 1.0);
        let color = Color::from_rgba8(r, g, b, (alpha * 255.0).round() as u8);
        let paint: PaintType = match layer
            .gradient
            .as_ref()
            .map(|g| gradient_brush(g, layer.opacity))
        {
            Some(Brush::Gradient(gradient)) => PaintType::Gradient(gradient),
            _ => PaintType::Solid(color),
        };
        let brush_space = layer
            .gradient
            .as_ref()
            .map(|g| g.space)
            .filter(|space| *space != crate::Transform::IDENTITY)
            .map(|space| Affine::new(space.0));
        let placement = Affine::new(layer.transform.0);
        scene.set_transform(placement);
        scene.reset_paint_transform();
        scene.reset_tint();
        // A blended item blends as it is drawn, straight onto what is
        // beneath: one shape blended is the same picture as one shape in a
        // layer of its own blended, without the layer, and a layer each
        // for a hundred lamps costs the GPU a pass each. A blended group
        // is still a layer, since it is composited as one picture.
        let blended = None;
        scene.set_blend_mode(blend_mode(layer.blend).unwrap_or_default());
        match layer.shape {
            ResolvedShape::BlendBegin { blend } => {
                scene.reset_transform();
                if let Some(mode) = blend_mode(blend) {
                    scene.push_blend_layer(mode);
                } else {
                    scene.push_opacity_layer(1.0);
                }
            }
            ResolvedShape::BlendEnd => scene.pop_layer(),
            // A clip that only clips, not a layer of its own: what is
            // drawn inside it still blends with what is beneath, as it
            // does in the classic renderer. A clip layer would draw it on
            // nothing first, and a multiply would have nothing to darken.
            ResolvedShape::ClipBegin { shape } => match clip_path(&shape) {
                Some(path) => scene.push_clip_path(&path),
                // Whatever is not a shape clips nothing, but a clip is
                // pushed all the same so the end balances.
                None => scene.push_clip_rect(&Rect::new(-1e9, -1e9, 1e9, 1e9)),
            },
            ResolvedShape::ClipEnd => scene.pop_clip(),
            ResolvedShape::Rect {
                x,
                y,
                width,
                height,
            } => {
                fill(scene, paint, brush_space);
                scene.fill_rect(&Rect::new(x, y, x + width, y + height));
            }
            ResolvedShape::Circle { cx, cy, radius } => {
                fill(scene, paint, brush_space);
                scene.fill_path(&Circle::new((cx, cy), radius).to_path(TOLERANCE));
            }
            ResolvedShape::Polygon { points } => {
                let mut path = vello::kurbo::BezPath::new();
                for (i, &[x, y]) in points.iter().enumerate() {
                    if i == 0 {
                        path.move_to((x, y));
                    } else {
                        path.line_to((x, y));
                    }
                }
                path.close_path();
                fill(scene, paint, brush_space);
                scene.fill_path(&path);
            }
            ResolvedShape::Path {
                elements,
                stroke,
                stroke_space,
            } => {
                let path = bez_path(&elements);
                if layer.color[3] > 0 || layer.gradient.is_some() {
                    fill(scene, paint, brush_space);
                    scene.fill_path(&path);
                }
                if let Some(([r, g, b, a], width)) = stroke {
                    let alpha = (f64::from(a) / 255.0 * layer.opacity).clamp(0.0, 1.0);
                    scene.reset_paint_transform();
                    scene.set_paint(Color::from_rgba8(r, g, b, (alpha * 255.0).round() as u8));
                    scene.set_stroke(Stroke::new(width));
                    match stroke_space.map(|space| (space, space.invert())) {
                        None => scene.stroke_path(&path),
                        Some((space, Some(back))) => {
                            scene.set_transform(placement * Affine::new(space.0));
                            scene.stroke_path(&(Affine::new(back.0) * path));
                        }
                        Some((_, None)) => {}
                    }
                }
            }
            ResolvedShape::GlyphRun {
                font,
                size,
                glyphs,
                border,
                ..
            } => {
                let font = self.images.font(&font);
                let run = || {
                    glyphs.iter().map(|g| glifo::Glyph {
                        id: g.id,
                        x: g.x as f32,
                        y: g.y as f32,
                    })
                };
                if let Some(([r, g, b, a], width)) = border {
                    let alpha = (f64::from(a) / 255.0 * layer.opacity).clamp(0.0, 1.0);
                    scene.set_paint(Color::from_rgba8(r, g, b, (alpha * 255.0).round() as u8));
                    scene.set_stroke(Stroke::new(width * 2.0).with_join(Join::Round));
                    let _ = scene
                        .glyph_run(self.resources, &font)
                        .font_size(size as f32)
                        .atlas_cache(true)
                        .stroke_glyphs(run());
                }
                scene.set_paint(color);
                let _ = scene
                    .glyph_run(self.resources, &font)
                    .font_size(size as f32)
                    .atlas_cache(true)
                    .fill_glyphs(run());
            }
            ResolvedShape::Image {
                image,
                source,
                x,
                y,
                width,
                height,
                tile,
                nearest,
            } => {
                let Some(data) = self.engine.image(&image) else {
                    return close(scene, blended);
                };
                let (tile_w, tile_h, ox, oy) = match tile {
                    None => (width, height, 0.0, 0.0),
                    Some(tile) => (tile.width, tile.height, tile.offset[0], tile.offset[1]),
                };
                let [a, b, ..] = placement.as_coeffs();
                let onto = match self.engine.pixel_grid() || nearest {
                    true => f64::MAX,
                    false => tile_w * (a * a + b * b).sqrt(),
                };
                let pixels = self.images.fitted(&image, data, source, onto);
                let (pw, ph) = (f64::from(pixels.width), f64::from(pixels.height));
                let id = self.image(&pixels);
                let transform = placement
                    * Affine::translate((x + ox, y + oy))
                    * Affine::scale_non_uniform(tile_w / pw, tile_h / ph);
                let mut brush = atlas(id).with_alpha(layer.opacity as f32);
                if nearest {
                    brush = brush.with_quality(ImageQuality::Low);
                }
                if tile.is_some() {
                    brush = brush.with_extend(Extend::Repeat);
                }
                if layer.color != [255; 4] {
                    let [r, g, b, a] = layer.color;
                    scene.set_tint(Some(Tint {
                        color: Color::from_rgba8(r, g, b, a),
                        mode: TintMode::Multiply,
                    }));
                }
                scene.set_paint(brush);
                match tile {
                    Some(_) => {
                        scene.set_paint_transform(placement.inverse() * transform);
                        scene.fill_rect(&Rect::new(x, y, x + width, y + height));
                    }
                    None => {
                        scene.set_transform(transform);
                        scene.fill_rect(&Rect::new(0.0, 0.0, pw, ph));
                    }
                }
            }
            ResolvedShape::Bitmap {
                image,
                x,
                y,
                width,
                height,
            } => {
                let pixels = self.images.bitmap(&image);
                let id = self.image(&pixels);
                let (pw, ph) = (f64::from(image.width), f64::from(image.height));
                scene.set_transform(
                    placement
                        * Affine::translate((x, y))
                        * Affine::scale_non_uniform(width / pw, height / ph),
                );
                scene.set_paint(atlas(id).with_alpha(layer.opacity as f32));
                scene.fill_rect(&Rect::new(0.0, 0.0, pw, ph));
            }
        }
        close(scene, blended);
    }
}

/// The area on the canvas a blended item covers, when it can go into a
/// group with others: an item that draws, not a clip or a group marker,
/// with a box that is cheap to know.
fn groupable(item: &ResolvedLayer) -> Option<Rect> {
    if item.blend == cuelight_core::Blend::Normal {
        return None;
    }
    if matches!(
        item.shape,
        ResolvedShape::ClipBegin { .. }
            | ResolvedShape::ClipEnd
            | ResolvedShape::BlendBegin { .. }
            | ResolvedShape::BlendEnd
    ) {
        return None;
    }
    super::bounds(&item.shape).map(|b| Affine::new(item.transform.0).transform_rect_bbox(b))
}

/// Blended items drawn plainly into one layer, which is then blended once.
///
/// `vello_gpu` gives every blended draw a layer of its own, and each such
/// layer waits for the one before: a hundred lamps added onto a picture
/// cost a hundred rounds of render passes. Only items that overlap depend
/// on each other, though. Items of one blend mode that do not overlap
/// can share a layer, drawn plainly in it and blended once, which is the
/// same picture: each pixel of the layer is one item's. So a run of
/// blended items costs as many layers as its deepest stack of overlapping
/// items, not as many as it has items.
struct Group {
    blend: cuelight_core::Blend,
    areas: Vec<Rect>,
    items: Vec<ResolvedLayer>,
}

/// A brush drawing the pixels of a texture.
fn atlas(id: TextureId) -> Image {
    Image {
        image: ImageSource::external_texture(id, TextureRegion::Full, true),
        sampler: vello::peniko::ImageSampler::default(),
    }
}

/// Pop the layer a blended item was drawn into.
fn close(scene: &mut vello_gpu::Scene, blended: Option<vello::peniko::BlendMode>) {
    if blended.is_some() {
        scene.pop_layer();
    }
}

/// Set a fill's paint and where a gradient's own coordinates sit.
fn fill(scene: &mut vello_gpu::Scene, paint: PaintType, brush_space: Option<Affine>) {
    match brush_space {
        Some(space) => scene.set_paint_transform(space),
        None => scene.reset_paint_transform(),
    }
    scene.set_paint(paint);
}

/// A clip's shape as the path `vello_gpu` clips to.
fn clip_path(shape: &ResolvedShape) -> Option<vello::kurbo::BezPath> {
    Some(match *shape {
        ResolvedShape::Rect {
            x,
            y,
            width,
            height,
        } => Rect::new(x, y, x + width, y + height).to_path(TOLERANCE),
        ResolvedShape::Circle { cx, cy, radius } => {
            Circle::new((cx, cy), radius).to_path(TOLERANCE)
        }
        ResolvedShape::Path { ref elements, .. } => bez_path(elements),
        _ => return None,
    })
}
