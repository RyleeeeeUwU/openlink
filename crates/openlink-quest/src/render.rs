//! Draws decoded pictures into the eye swapchains.
//!
//! The picture holds both eyes side by side. Each eye's half is drawn full-screen into that
//! eye's swapchain image; the OpenXR compositor then reprojects it from the pose SteamVR
//! rendered with to the current head pose. A foveated picture (squeezed edges, see
//! `openlink_protocol::foveation`) is stretched back to full size on the way.
//!
//! The runtime starts the app's frame earlier the longer its drawing takes, so every
//! millisecond of GPU time here also makes the picture a millisecond older when it is seen.

use crate::egl;
use glow::HasContext;
use ndk::media::image_reader::Image;
use crate::decoder::Picture;
use openlink_protocol::foveation::Foveation;
use std::collections::VecDeque;

const VERTEX: &str = r#"#version 300 es
// A corner of the mesh: its place in the eye's view (0..1, y down) and in the decoded picture.
layout(location = 0) in vec2 place;
layout(location = 1) in vec2 source;
out vec2 uv;
void main() {
    uv = source;
    // GL framebuffers are bottom-up; the picture's first row is its top.
    gl_Position = vec4(place.x * 2.0 - 1.0, 1.0 - place.y * 2.0, 0.0, 1.0);
}
"#;

const FRAGMENT: &str = r#"
#extension GL_OES_EGL_image_external_essl3 : require
// highp: texture coordinates across a 4000-pixel picture need more than mediump's 11 bits.
// In fp16, u in [0.5, 1) moves in steps of 2^-11, i.e. 2 texels: the right eye's half of the
// picture came out visibly pixelated while the left (u < 0.5, finer steps) looked fine.
precision highp float;
uniform samplerExternalOES picture;
in vec2 uv;
out vec4 color;
vec3 srgb_to_linear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(vec3(0.04045), c));
}
void main() {
    vec3 c = texture(picture, uv).rgb;
#ifdef ENCODED_ON_WRITE
    c = srgb_to_linear(c);
#endif
    color = vec4(c, 1.0);
}
"#;

/// How far (encoded pixels) the mesh may stray from the true foveation mapping between its
/// lines, all of it in the blurred outer part of the view (see [`Foveation::lines`]). Compared
/// with exact math in Beat Saber's menu, at bands of 10, 25 and 40%, 99.7% of the 8-bit values
/// differ by 2 levels at most and none by more than 7. That takes about 145 lines each way and
/// 0.2 ms more than the coarsest mesh; at 1/16 the largest difference is 22 levels, for 0.1 ms less.
const MESH_TOLERANCE: f32 = 1.0 / 64.0;

const TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

/// Decoded pictures stay alive until the GPU is surely done with them.
const KEEP: usize = 3;

struct Current {
    image: Image,
    egl_image: Option<egl::Image>,
    info: Picture,
    /// Per eye: u0, v0, u1, v1.
    rects: [[f32; 4]; 2],
}

/// One eye's view cut into cells, each a straight piece of the foveation mapping. Working the
/// mapping out for every pixel took 1.4 ms of GPU time per frame on a Quest 3 (3172x3428 per
/// eye), as the texture could only be read once that was done; drawn like this it takes 0.3.
struct Mesh {
    vao: glow::VertexArray,
    vertices: glow::Buffer,
    indices: glow::Buffer,
    count: i32,
    /// What it was built for: how the picture is foveated and where this eye's part of it is.
    built_for: Option<(Option<Foveation>, [f32; 4])>,
}

impl Mesh {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let mesh = Self {
            vao: gl.create_vertex_array()?,
            vertices: gl.create_buffer()?,
            indices: gl.create_buffer()?,
            count: 0,
            built_for: None,
        };
        gl.bind_vertex_array(Some(mesh.vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(mesh.vertices));
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(mesh.indices));
        for i in 0..2 {
            gl.enable_vertex_attrib_array(i);
            gl.vertex_attrib_pointer_f32(i, 2, glow::FLOAT, false, 16, 8 * i as i32);
        }
        gl.bind_vertex_array(None);
        Ok(mesh)
    }

    /// Rebuilds the mesh of `eye` if the stream's layout changed. Leaves its VAO bound.
    unsafe fn bind(&mut self, gl: &glow::Context, eye: usize, foveation: Option<Foveation>, rect: [f32; 4]) {
        gl.bind_vertex_array(Some(self.vao));
        if self.built_for == Some((foveation, rect)) {
            return;
        }
        let [across, down] = [0, 1].map(|axis| match &foveation {
            Some(f) => f.lines(eye, axis, MESH_TOLERANCE),
            None => vec![[0.0, 0.0], [1.0, 1.0]],
        });
        let [u0, v0, u1, v1] = rect;
        let corners = down.iter().flat_map(|&[y, v]| across.iter().map(move |&[x, u]| [x, y, u0 + (u1 - u0) * u, v0 + (v1 - v0) * v]));
        let vertices: Vec<u8> = corners.flatten().flat_map(f32::to_ne_bytes).collect();
        // One strip per row of cells.
        let n = across.len() as u32;
        let strips = (0..down.len() as u32 - 1).flat_map(|row| (0..n).flat_map(move |i| [row * n + i, (row + 1) * n + i]).chain([u32::MAX]));
        let indices: Vec<u8> = strips.flat_map(u32::to_ne_bytes).collect();
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vertices));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &vertices, glow::STATIC_DRAW);
        gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, &indices, glow::STATIC_DRAW);
        self.count = (indices.len() / 4) as i32;
        self.built_for = Some((foveation, rect));
        log::info!("eye {eye}: mesh of {}x{} cells", across.len() - 1, down.len() - 1);
    }
}

pub struct Renderer {
    gl: glow::Context,
    program: glow::Program,
    /// Whether the GPU can store colors as they are (see [`Renderer::new`]).
    plain_writes: bool,
    meshes: [Mesh; 2],
    texture: glow::Texture,
    fbo: glow::Framebuffer,
    frames: VecDeque<Current>,
}

impl Renderer {
    pub fn new(gl: glow::Context) -> Result<Self, String> {
        // The decoder's colors are sRGB-encoded and so are the swapchain's: they only have to be
        // copied. By default the GPU encodes whatever is written to an sRGB image, and the shader
        // has to undo that first, a `pow` per channel that comes to 1.1 ms of GPU time per frame
        // on a Quest 3 and ends in the same bytes. With this extension (every Quest has it) the
        // encoding can be switched off.
        let plain_writes = gl.supported_extensions().contains("GL_EXT_sRGB_write_control");
        if !plain_writes {
            log::warn!("no GL_EXT_sRGB_write_control: colors are converted twice");
        }
        let fragment = format!("#version 300 es\n{}{FRAGMENT}", if plain_writes { "" } else { "#define ENCODED_ON_WRITE" });
        // SAFETY: GL calls on the thread where the context is current.
        unsafe {
            let program = gl.create_program()?;
            for (ty, src) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, fragment.as_str())] {
                let s = gl.create_shader(ty)?;
                gl.shader_source(s, src);
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(format!("shader: {}", gl.get_shader_info_log(s)));
                }
                gl.attach_shader(program, s);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(format!("program: {}", gl.get_program_info_log(program)));
            }
            gl.use_program(Some(program));
            if let Some(loc) = gl.get_uniform_location(program, "picture") {
                gl.uniform_1_i32(Some(&loc), 0);
            }
            let texture = gl.create_texture()?;
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(texture));
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            Ok(Self {
                meshes: [Mesh::new(&gl)?, Mesh::new(&gl)?],
                fbo: gl.create_framebuffer()?,
                program,
                plain_writes,
                texture,
                frames: VecDeque::new(),
                gl,
            })
        }
    }

    /// Switches to a newly decoded picture. Returns the info of the picture now shown.
    pub fn update(&mut self, egl: &egl::Context, new: Option<(Image, Picture)>) -> Option<Picture> {
        if let Some((image, info)) = new {
            match Self::prepare(egl, image, info) {
                Ok(c) => {
                    // SAFETY: GL calls on the render thread.
                    unsafe { self.gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(self.texture)) };
                    egl.bind_external(c.egl_image.as_ref().unwrap());
                    self.frames.push_back(c);
                    while self.frames.len() > KEEP {
                        let mut old = self.frames.pop_front().unwrap();
                        if let Some(i) = old.egl_image.take() {
                            egl.destroy(i);
                        }
                    }
                }
                Err(e) => log::warn!("cannot show picture: {e}"),
            }
        }
        self.frames.back().map(|c| c.info)
    }

    /// Lets go of the pictures of a connection that is over.
    pub fn clear(&mut self, egl: &egl::Context) {
        for mut old in self.frames.drain(..) {
            if let Some(i) = old.egl_image.take() {
                egl.destroy(i);
            }
        }
    }

    fn prepare(egl: &egl::Context, image: Image, info: Picture) -> Result<Current, String> {
        let buffer = image.hardware_buffer().map_err(|e| format!("hardware buffer: {e:?}"))?;
        let desc = buffer.describe();
        let crop = image.crop_rect().map_err(|e| format!("crop: {e:?}"))?;
        let egl_image = egl.import(buffer.as_ptr().cast())?;
        let (w, h) = (desc.width as f32, desc.height as f32);
        let (left, top) = (crop.left as f32 / w, crop.top as f32 / h);
        let (right, bottom) = (crop.right as f32 / w, crop.bottom as f32 / h);
        let mid = (left + right) / 2.0;
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            log::info!(
                "decoded picture: buffer {}x{} (stride {}), crop {:?}; eye rects left {:?} right {:?}",
                desc.width,
                desc.height,
                desc.stride,
                (crop.left, crop.top, crop.right, crop.bottom),
                [left, top, mid, bottom],
                [mid, top, right, bottom]
            )
        });
        Ok(Current {
            image,
            egl_image: Some(egl_image),
            info,
            rects: [[left, top, mid, bottom], [mid, top, right, bottom]],
        })
    }

    /// Draws `eye` of the current picture into a swapchain image.
    pub fn draw(&mut self, eye: usize, target: u32, width: i32, height: i32) {
        let Some(c) = self.frames.back() else { return };
        let gl = &self.gl;
        // SAFETY: GL calls on the render thread; `target` is a live swapchain texture.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(glow::NativeTexture(std::num::NonZeroU32::new(target).unwrap())),
                0,
            );
            gl.viewport(0, 0, width, height);
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::SCISSOR_TEST);
            if self.plain_writes {
                gl.disable(glow::FRAMEBUFFER_SRGB);
            }
            gl.enable(glow::PRIMITIVE_RESTART_FIXED_INDEX);
            gl.use_program(Some(self.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(self.texture));
            // Each picture is unwarped with the parameters it was encoded with.
            let mesh = &mut self.meshes[eye];
            mesh.bind(gl, eye, c.info.info.foveation, c.rects[eye]);
            gl.draw_elements(glow::TRIANGLE_STRIP, mesh.count, glow::UNSIGNED_INT, 0);
            gl.bind_vertex_array(None);
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, None, 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        let _ = &c.image;
    }
}
