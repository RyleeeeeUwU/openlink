//! The status screen: a line of text on a small panel in front of the user while no PC streams to
//! the headset (`openlink_client::status` says which text, and where the panel stands).
//!
//! It is a layer of its own (a quad), drawn once per text rather than once per frame, and takes
//! no part in streaming: once a PC has taken over, its swapchain is gone and nothing here runs.
//! Android draws the text, so no font has to be shipped.

use android_activity::AndroidApp;
use glam::{Quat, Vec3};
use glow::HasContext;
use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str};
use openlink_client::status::{Panel, Phase};
use openxr as xr;

/// The panel in pixels and metres: 28 pixels per degree at 2 m, about what a Quest 3 shows.
const WIDTH: i32 = 1024;
const HEIGHT: i32 = 320;
const WIDTH_M: f32 = 1.28;

/// The title's and the line's text size, baseline (pixels from the top) and colour (ARGB).
const TITLE: (f32, f32, u32) = (72.0, 140.0, 0xFFFF_FFFF);
const LINE: (f32, f32, u32) = (46.0, 225.0, 0xFFB4_BAC4);
/// Black, as everything around the panel, so it has no visible edge.
const BACKGROUND: u32 = 0xFF00_0000;

pub struct StatusScreen {
    app: AndroidApp,
    gl: glow::Context,
    panel: Option<Panel>,
    screen: Option<Screen>,
    /// A text that could not be drawn is not tried again every frame.
    failed: Option<Phase>,
}

struct Screen {
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    images: Vec<u32>,
    /// The text its newest image shows.
    shows: Option<Phase>,
}

impl StatusScreen {
    pub fn new(app: AndroidApp, gl: glow::Context) -> Self {
        Self { app, gl, panel: None, screen: None, failed: None }
    }

    pub fn visible(&self) -> bool {
        self.screen.is_some()
    }

    pub fn hide(&mut self) {
        self.screen = None;
        self.panel = None;
        self.failed = None;
    }

    /// The layer showing `phase`'s text for a head located at `head` in `space`; `None` if the
    /// head is not tracked yet or the text cannot be shown.
    pub fn layer<'a>(
        &'a mut self,
        session: &xr::Session<xr::OpenGlEs>,
        space: &'a xr::Space,
        head: Option<xr::SpaceLocation>,
        phase: Phase,
    ) -> Option<xr::CompositionLayerQuad<'a, xr::OpenGlEs>> {
        if let Some(h) = head {
            let valid = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
            if h.location_flags.contains(valid) {
                let (p, q) = (h.pose.position, h.pose.orientation);
                let look = Quat::from_xyzw(q.x, q.y, q.z, q.w).normalize();
                self.panel = Some(Panel::follow(self.panel, Vec3::new(p.x, p.y, p.z), look));
            }
        }
        let panel = self.panel?;
        if self.screen.as_ref().is_none_or(|s| s.shows != Some(phase)) && self.failed != Some(phase) {
            if let Err(e) = self.show(session, phase) {
                log::warn!("cannot show the status text: {e}");
                self.failed = Some(phase);
                self.screen = None;
            }
        }
        let screen = self.screen.as_ref().filter(|s| s.shows == Some(phase))?;
        let (p, q) = (panel.position, panel.orientation);
        Some(
            xr::CompositionLayerQuad::new()
                .space(space)
                .eye_visibility(xr::EyeVisibility::BOTH)
                .sub_image(xr::SwapchainSubImage::new().swapchain(&screen.swapchain).image_rect(xr::Rect2Di {
                    offset: xr::Offset2Di { x: 0, y: 0 },
                    extent: xr::Extent2Di { width: WIDTH, height: HEIGHT },
                }))
                .pose(xr::Posef {
                    orientation: xr::Quaternionf { x: q.x, y: q.y, z: q.z, w: q.w },
                    position: xr::Vector3f { x: p.x, y: p.y, z: p.z },
                })
                .size(xr::Extent2Df { width: WIDTH_M, height: WIDTH_M * HEIGHT as f32 / WIDTH as f32 }),
        )
    }

    /// Draws `phase`'s text into the next image, which the layer shows from then on.
    fn show(&mut self, session: &xr::Session<xr::OpenGlEs>, phase: Phase) -> Result<(), String> {
        let text = phase.text();
        log::info!("status screen: {}", text.join(". "));
        let pixels = draw_text(&self.app, text)?;
        if self.screen.is_none() {
            let (swapchain, images) = crate::app::create_swapchain(session, (WIDTH, HEIGHT))?;
            self.screen = Some(Screen { swapchain, images, shows: None });
        }
        let screen = self.screen.as_mut().unwrap();
        let index = screen.swapchain.acquire_image().map_err(|e| format!("acquire: {e}"))?;
        screen.swapchain.wait_image(xr::Duration::INFINITE).map_err(|e| format!("wait: {e}"))?;
        // SAFETY: GL calls on the render thread; the target is a live swapchain texture.
        let copied = unsafe { copy(&self.gl, &pixels, screen.images[index as usize]) };
        screen.swapchain.release_image().map_err(|e| format!("release: {e}"))?;
        copied?;
        screen.shows = Some(phase);
        Ok(())
    }
}

/// Copies `pixels` (RGBA, sRGB, top row first) into the texture `target`, turned the way up GL
/// wants it. Through a framebuffer, as the eyes are drawn: whether a runtime's swapchain images
/// can be uploaded into directly is up to it.
unsafe fn copy(gl: &glow::Context, pixels: &[u8], target: u32) -> Result<(), String> {
    let target = glow::NativeTexture(std::num::NonZeroU32::new(target).ok_or("no texture")?);
    // Errors of earlier calls are not this one's.
    while gl.get_error() != glow::NO_ERROR {}
    let source = gl.create_texture()?;
    gl.active_texture(glow::TEXTURE0);
    gl.bind_texture(glow::TEXTURE_2D, Some(source));
    gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::SRGB8_ALPHA8, WIDTH, HEIGHT);
    gl.tex_sub_image_2d(
        glow::TEXTURE_2D,
        0,
        0,
        0,
        WIDTH,
        HEIGHT,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(Some(pixels)),
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
    let (from, to) = (gl.create_framebuffer()?, gl.create_framebuffer()?);
    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(from));
    gl.framebuffer_texture_2d(glow::READ_FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(source), 0);
    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(to));
    gl.framebuffer_texture_2d(glow::DRAW_FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(target), 0);
    let complete = [glow::READ_FRAMEBUFFER, glow::DRAW_FRAMEBUFFER]
        .into_iter()
        .all(|f| gl.check_framebuffer_status(f) == glow::FRAMEBUFFER_COMPLETE);
    gl.disable(glow::SCISSOR_TEST);
    // Decoded on the way out and encoded again on the way in, so the colours stay what they
    // are. The renderer switches this off again for its own drawing (`Renderer::draw`).
    if gl.supported_extensions().contains("GL_EXT_sRGB_write_control") {
        gl.enable(glow::FRAMEBUFFER_SRGB);
    }
    gl.blit_framebuffer(0, 0, WIDTH, HEIGHT, 0, HEIGHT, WIDTH, 0, glow::COLOR_BUFFER_BIT, glow::NEAREST);
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    gl.delete_framebuffer(from);
    gl.delete_framebuffer(to);
    gl.delete_texture(source);
    match (complete, gl.get_error()) {
        (true, glow::NO_ERROR) => Ok(()),
        (complete, error) => Err(format!("GL error {error:#x}, framebuffers complete: {complete}")),
    }
}

/// The text as pixels (RGBA, top row first), centred, drawn by `android.graphics`.
fn draw_text(app: &AndroidApp, [title, line]: [&str; 2]) -> Result<Vec<u8>, String> {
    let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    let buffer = (pixels.as_mut_ptr(), pixels.len());
    crate::audio::with_activity(app, |env, _| {
        let drawn = env.with_local_frame(32, |env| -> jni::errors::Result<()> {
            let config = env
                .get_static_field(
                    jni_str!("android/graphics/Bitmap$Config"),
                    jni_str!("ARGB_8888"),
                    jni_sig!("Landroid/graphics/Bitmap$Config;"),
                )?
                .l()?;
            let bitmap = env
                .call_static_method(
                    jni_str!("android/graphics/Bitmap"),
                    jni_str!("createBitmap"),
                    jni_sig!("(IILandroid/graphics/Bitmap$Config;)Landroid/graphics/Bitmap;"),
                    &[JValue::Int(WIDTH), JValue::Int(HEIGHT), JValue::Object(&config)],
                )?
                .l()?;
            let canvas = env.new_object(
                jni_str!("android/graphics/Canvas"),
                jni_sig!("(Landroid/graphics/Bitmap;)V"),
                &[JValue::Object(&bitmap)],
            )?;
            env.call_method(&canvas, jni_str!("drawColor"), jni_sig!("(I)V"), &[JValue::Int(BACKGROUND as i32)])?;
            const ANTI_ALIAS_FLAG: i32 = 1;
            let paint =
                env.new_object(jni_str!("android/graphics/Paint"), jni_sig!("(I)V"), &[JValue::Int(ANTI_ALIAS_FLAG)])?;
            let center = env
                .get_static_field(
                    jni_str!("android/graphics/Paint$Align"),
                    jni_str!("CENTER"),
                    jni_sig!("Landroid/graphics/Paint$Align;"),
                )?
                .l()?;
            env.call_method(
                &paint,
                jni_str!("setTextAlign"),
                jni_sig!("(Landroid/graphics/Paint$Align;)V"),
                &[JValue::Object(&center)],
            )?;
            for (text, (size, baseline, color)) in [(title, TITLE), (line, LINE)] {
                env.call_method(&paint, jni_str!("setTextSize"), jni_sig!("(F)V"), &[JValue::Float(size)])?;
                env.call_method(&paint, jni_str!("setColor"), jni_sig!("(I)V"), &[JValue::Int(color as i32)])?;
                let text = env.new_string(text)?;
                env.call_method(
                    &canvas,
                    jni_str!("drawText"),
                    jni_sig!("(Ljava/lang/String;FFLandroid/graphics/Paint;)V"),
                    &[
                        JValue::Object(&text),
                        JValue::Float(WIDTH as f32 / 2.0),
                        JValue::Float(baseline),
                        JValue::Object(&paint),
                    ],
                )?;
            }
            // ARGB_8888 is R, G, B, A in memory.
            // SAFETY: `pixels` outlives this call, and nothing keeps the buffer after it.
            let buffer = JObject::from(unsafe { env.new_direct_byte_buffer(buffer.0, buffer.1) }?);
            env.call_method(
                &bitmap,
                jni_str!("copyPixelsToBuffer"),
                jni_sig!("(Ljava/nio/Buffer;)V"),
                &[JValue::Object(&buffer)],
            )?;
            env.call_method(&bitmap, jni_str!("recycle"), jni_sig!("()V"), &[])?;
            Ok(())
        });
        // A pending exception would fail the next JNI call, wherever that is.
        if drawn.is_err() && env.exception_check() {
            env.exception_clear();
        }
        drawn
    })
    .map_err(|e| format!("text: {e}"))?;
    Ok(pixels)
}
