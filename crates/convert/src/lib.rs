//! BGRA → NV12 colour conversion (plus crop, rotation and letterboxing) on
//! the fixed-function D3D11 Video Processor. No shaders, no CPU copies.
//!
//! Every `unsafe` call in this crate is in this file; `geometry` is pure.

pub mod geometry;

use std::mem::ManuallyDrop;

use tracing::{info, warn};
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_ARRAY_VPOV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR,
    D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CAPS, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_ROTATION, D3D11_VIDEO_PROCESSOR_ROTATION_180,
    D3D11_VIDEO_PROCESSOR_ROTATION_270, D3D11_VIDEO_PROCESSOR_ROTATION_90,
    D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

use geometry::Edges;
pub use geometry::{Region, Rotation};

#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("video processor does not support {0}")]
    Unsupported(&'static str),
    #[error("invalid crop region: nothing left after clamping to the {0}x{1} input")]
    EmptyCrop(u32, u32),
    #[error("{context} failed: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

trait Ctx<T> {
    fn ctx(self, context: &'static str) -> Result<T, ConvertError>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, ConvertError> {
        self.map_err(|source| ConvertError::Windows { context, source })
    }
}

/// What the converter reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDesc {
    pub width: u32,
    pub height: u32,
    pub rotation: Rotation,
    /// Region of the input to keep, in input pixels. Not combinable with rotation.
    pub crop: Option<Region>,
}

/// Up to this many distinct textures get a cached view (Desktop Duplication
/// cycles through 2–3 surfaces; the NV12 pool is a handful).
const VIEW_CACHE: usize = 16;

/// Small fixed-capacity cache from texture (+subresource) to a view. Holds a
/// reference to the texture so its address can't be reused while cached.
struct ViewCache<V> {
    entries: Vec<(ID3D11Texture2D, u32, V)>,
    next_evict: usize,
}

impl<V> ViewCache<V> {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(VIEW_CACHE),
            next_evict: 0,
        }
    }

    #[inline]
    fn get(&self, tex: &ID3D11Texture2D, sub: u32) -> Option<&V> {
        self.entries
            .iter()
            .find(|(t, s, _)| t.as_raw() == tex.as_raw() && *s == sub)
            .map(|(_, _, v)| v)
    }

    /// Only reached on a cache miss (warm-up or after a device/duplication change).
    fn insert(&mut self, tex: &ID3D11Texture2D, sub: u32, view: V) -> &V {
        let idx = if self.entries.len() < VIEW_CACHE {
            self.entries.push((tex.clone(), sub, view));
            self.entries.len() - 1
        } else {
            let i = self.next_evict;
            self.next_evict = (i + 1) % VIEW_CACHE;
            self.entries[i] = (tex.clone(), sub, view);
            i
        };
        &self.entries[idx].2
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.next_evict = 0;
    }
}

pub struct VideoConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    inputs: ViewCache<ID3D11VideoProcessorInputView>,
    outputs: ViewCache<ID3D11VideoProcessorOutputView>,
    /// Set if the driver refused a view on the source texture directly; we
    /// then copy into this texture first (one GPU copy per frame).
    copy_fallback: Option<ID3D11Texture2D>,
    input: InputDesc,
    output_width: u32,
    output_height: u32,
    /// The recorded part of the input (crop, or the whole input).
    view: Region,
    /// Where that lands in the output (letterboxed if sizes differ).
    picture: Region,
    cursor_supported: bool,
    cursor: Option<CursorTexture>,
    /// Frames whose cursor pass failed (the frame was kept without cursor).
    pub cursor_errors: u64,
    /// BGRA full-range output (preview) instead of NV12 BT.709 limited.
    rgb_output: bool,
    /// The driver blends the cursor stream in full range (see
    /// [`cursor_is_full_range`]); cursor images are squeezed to match.
    squeeze_cursor: bool,
}

struct CursorTexture {
    _texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
    width: u32,
    height: u32,
}

fn rect(e: Edges) -> RECT {
    RECT {
        left: e.left,
        top: e.top,
        right: e.right,
        bottom: e.bottom,
    }
}

fn stream(view: Option<ID3D11VideoProcessorInputView>) -> D3D11_VIDEO_PROCESSOR_STREAM {
    D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: BOOL::from(view.is_some()),
        OutputIndex: 0,
        InputFrameOrField: 0,
        PastFrames: 0,
        FutureFrames: 0,
        ppPastSurfaces: std::ptr::null_mut(),
        pInputSurface: ManuallyDrop::new(view),
        ppFutureSurfaces: std::ptr::null_mut(),
        ppPastSurfacesRight: std::ptr::null_mut(),
        pInputSurfaceRight: ManuallyDrop::new(None),
        ppFutureSurfacesRight: std::ptr::null_mut(),
    }
}

impl VideoConverter {
    /// `output_size` fixes the encoded size for the whole recording. If the
    /// input no longer matches it (desktop resolution changed), the picture is
    /// fitted inside with black bars, by the same fixed-function hardware.
    pub fn new(
        device: &ID3D11Device,
        input: InputDesc,
        output_size: Option<(u32, u32)>,
    ) -> Result<Self, ConvertError> {
        let mut converter = Self::with_output(device, input, output_size, false)?;
        if converter.cursor_supported {
            converter.squeeze_cursor = cursor_is_full_range(device).unwrap_or_else(|e| {
                warn!(error = %e, "could not check the cursor's colour range");
                false
            });
        }
        Ok(converter)
    }

    /// Same fixed-function path, but writing BGRA (full-range RGB) scaled to
    /// `output_size`, letterboxed: for the UI preview (a swap chain buffer).
    pub fn new_preview(
        device: &ID3D11Device,
        input: InputDesc,
        output_size: (u32, u32),
    ) -> Result<Self, ConvertError> {
        Self::with_output(device, input, Some(output_size), true)
    }

    fn with_output(
        device: &ID3D11Device,
        input: InputDesc,
        output_size: Option<(u32, u32)>,
        rgb_output: bool,
    ) -> Result<Self, ConvertError> {
        let crop = match input.crop {
            Some(c) => Some(
                geometry::align_crop(c, input.width, input.height)
                    .ok_or(ConvertError::EmptyCrop(input.width, input.height))?,
            ),
            None => None,
        };
        if crop.is_some() && input.rotation != Rotation::None {
            return Err(ConvertError::Unsupported("crop on a rotated display"));
        }
        let input = InputDesc { crop, ..input };
        let (output_width, output_height) = output_size.unwrap_or_else(|| {
            geometry::output_size(input.width, input.height, crop, input.rotation)
        });

        let video_device: ID3D11VideoDevice = device
            .cast()
            .ctx("query ID3D11VideoDevice (device needs VIDEO_SUPPORT)")?;
        // SAFETY: valid device; returns the immediate context.
        let context = unsafe { device.GetImmediateContext() }.ctx("GetImmediateContext")?;
        let video_context: ID3D11VideoContext1 = context.cast().ctx("query ID3D11VideoContext1")?;

        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: input.width,
            InputHeight: input.height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: valid video device; `content` lives for the call.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .ctx("CreateVideoProcessorEnumerator")?;
        check_format(
            &enumerator,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32,
            "BGRA input",
        )?;
        let (out_format, out_name) = if rgb_output {
            (DXGI_FORMAT_B8G8R8A8_UNORM, "BGRA output")
        } else {
            (DXGI_FORMAT_NV12, "NV12 output")
        };
        check_format(
            &enumerator,
            out_format,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32,
            out_name,
        )?;
        // SAFETY: valid video device and enumerator.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .ctx("CreateVideoProcessor")?;

        let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        // SAFETY: valid enumerator; caps is a valid out-pointer.
        let max_streams = unsafe { enumerator.GetVideoProcessorCaps(&mut caps) }
            .map_or(1, |()| caps.MaxInputStreams);
        // The cursor is a second input stream blended over the desktop.
        let cursor_supported = max_streams >= 2 && input.rotation == Rotation::None;

        let view = crop.unwrap_or(Region {
            x: 0,
            y: 0,
            width: input.width,
            height: input.height,
        });
        let (pic_w, pic_h) = if input.rotation.swaps_axes() {
            (view.height, view.width)
        } else {
            (view.width, view.height)
        };
        let picture = geometry::fit_rect(pic_w, pic_h, output_width, output_height);

        let converter = Self {
            device: device.clone(),
            context,
            video_device,
            video_context,
            enumerator,
            processor,
            inputs: ViewCache::new(),
            outputs: ViewCache::new(),
            copy_fallback: None,
            input,
            output_width,
            output_height,
            view,
            picture,
            cursor_supported,
            cursor: None,
            cursor_errors: 0,
            rgb_output,
            squeeze_cursor: false,
        };
        converter.configure();
        converter.set_full_rects();
        info!(
            input = %format_args!("{}x{}", input.width, input.height),
            output = %format_args!("{output_width}x{output_height}"),
            crop = ?crop,
            rotation = ?input.rotation,
            max_input_streams = max_streams,
            cursor_supported,
            "{}",
            if rgb_output {
                "video processor ready (BGRA -> BGRA preview)"
            } else {
                "video processor ready (BGRA -> NV12, BT.709 limited range)"
            }
        );
        Ok(converter)
    }

    /// Replaces the cursor image (straight-alpha BGRA, `width * 4` per row).
    /// Uploads it to a small GPU texture: only when the shape changes, never
    /// per frame.
    pub fn set_cursor_image(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), ConvertError> {
        if !self.cursor_supported || width == 0 || height == 0 {
            return Ok(());
        }
        if bgra.len() < (width * height * 4) as usize {
            return Err(ConvertError::Unsupported(
                "cursor image smaller than its size",
            ));
        }
        let squeezed;
        let bgra = if self.squeeze_cursor {
            squeezed = squeeze_range(bgra);
            &squeezed
        } else {
            bgra
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: valid device; `bgra` holds width*height*4 bytes (checked
        // above) and outlives the call, as do desc/init/out-pointer.
        unsafe {
            self.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
        }
        .ctx("CreateTexture2D (cursor)")?;
        let tex = tex.ok_or(ConvertError::Unsupported("CreateTexture2D returned null"))?;
        let view = self.create_input_view(&tex)?;
        self.cursor = Some(CursorTexture {
            _texture: tex,
            view,
            width,
            height,
        });
        Ok(())
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.output_width, self.output_height)
    }

    pub fn input(&self) -> &InputDesc {
        &self.input
    }

    /// Stream 0 and output rects for the whole picture (pass 1). The cursor
    /// pass narrows them and calls this again afterwards.
    fn set_full_rects(&self) {
        let full_out = RECT {
            left: 0,
            top: 0,
            right: self.output_width as i32,
            bottom: self.output_height as i32,
        };
        let (v, p) = (self.view, self.picture);
        let src = RECT {
            left: v.x as i32,
            top: v.y as i32,
            right: (v.x + v.width) as i32,
            bottom: (v.y + v.height) as i32,
        };
        let dest = RECT {
            left: p.x as i32,
            top: p.y as i32,
            right: (p.x + p.width) as i32,
            bottom: (p.y + p.height) as i32,
        };
        let vc = &self.video_context;
        let vp = &self.processor;
        // SAFETY: valid video context and processor; the rects outlive the
        // calls. These calls only set state.
        unsafe {
            vc.VideoProcessorSetStreamSourceRect(vp, 0, BOOL::from(true), Some(&src));
            vc.VideoProcessorSetStreamDestRect(vp, 0, BOOL::from(true), Some(&dest));
            vc.VideoProcessorSetOutputTargetRect(vp, BOOL::from(true), Some(&full_out));
        }
    }

    /// One-time processor state. Only the rects change per frame, and only
    /// while a cursor is drawn.
    fn configure(&self) {
        let vc = &self.video_context;
        let vp = &self.processor;
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        // SAFETY: valid video context and processor; all pointers are to
        // locals that outlive each call. These calls only set state.
        unsafe {
            vc.VideoProcessorSetStreamFrameFormat(vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vc.VideoProcessorSetStreamColorSpace1(vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vc.VideoProcessorSetOutputColorSpace1(
                vp,
                if self.rgb_output {
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                },
            );
            // No denoise/edge-enhance/etc.: pure format conversion.
            vc.VideoProcessorSetStreamAutoProcessingMode(vp, 0, BOOL::from(false));
            vc.VideoProcessorSetOutputBackgroundColor(vp, BOOL::from(false), &black);
            let rot = rotation(self.input.rotation);
            vc.VideoProcessorSetStreamRotation(
                vp,
                0,
                BOOL::from(rot != D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY),
                rot,
            );
            if self.cursor_supported {
                // Stream 1: the cursor, alpha-blended over stream 0. Its
                // rects are set per frame (the pointer moves).
                vc.VideoProcessorSetStreamFrameFormat(vp, 1, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                vc.VideoProcessorSetStreamColorSpace1(
                    vp,
                    1,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc.VideoProcessorSetStreamAutoProcessingMode(vp, 1, BOOL::from(false));
                vc.VideoProcessorSetStreamAlpha(vp, 1, BOOL::from(true), 1.0);
            }
        }
    }

    /// Drops cached input views (call when the source textures change, e.g.
    /// after Desktop Duplication is recreated).
    pub fn forget_inputs(&mut self) {
        self.inputs.clear();
    }

    /// Converts `src` (BGRA, subresource 0) into `dst[dst_subresource]` (NV12),
    /// blending the cursor image at `cursor` (top-left, input pixels) if given.
    /// Hot path: after warm-up, no allocations and no view creation.
    pub fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
        dst_subresource: u32,
        cursor: Option<(i32, i32)>,
    ) -> Result<(), ConvertError> {
        let input_tex = match &self.copy_fallback {
            Some(copy) => {
                // SAFETY: same device, same size and format (created from src's desc).
                unsafe { self.context.CopyResource(copy, src) };
                copy.clone()
            }
            None => src.clone(),
        };
        let input_view = match self.input_view(&input_tex) {
            Ok(v) => v,
            Err(e) if self.copy_fallback.is_none() => {
                warn!(error = %e, "video processor cannot read the capture texture directly; using one GPU copy per frame");
                let copy = create_texture_like(&self.device, src)?;
                // SAFETY: as above.
                unsafe { self.context.CopyResource(&copy, src) };
                self.copy_fallback = Some(copy.clone());
                self.input_view(&copy)?
            }
            Err(e) => return Err(e),
        };
        let output_view = self.output_view(dst, dst_subresource)?;

        // Pass 1: the whole picture, a single stream. Intel runs that on the
        // fixed-function video engine; with the cursor as a second stream
        // the driver moved the whole Blt to the 3D engine (measured at
        // 1366x768, 60 fps: 5.7% of Intel 3D, 0% once single-stream).
        self.blt(&output_view, Some(input_view.clone()), None)?;

        // Pass 2: redraw only the small even-aligned patch under the cursor,
        // with the cursor blended on top. Plain arithmetic plus a few state
        // calls; no allocation.
        let patch = match (cursor, &self.cursor) {
            (Some((x, y)), Some(c)) => {
                geometry::cursor_rects(x, y, c.width, c.height, self.view, self.picture).and_then(
                    |(s, d)| {
                        geometry::cursor_patch(d, self.view, self.picture)
                            .map(|(pin, pout)| (s, d, pin, pout, c.view.clone()))
                    },
                )
            }
            _ => None,
        };
        if let Some((cur_src, cur_dst, patch_in, patch_out, cursor_view)) = patch {
            let vc = &self.video_context;
            let vp = &self.processor;
            // SAFETY: valid context/processor; stream 1 exists (a cursor is
            // only kept when cursor_supported); rects outlive the calls.
            unsafe {
                vc.VideoProcessorSetStreamSourceRect(vp, 1, BOOL::from(true), Some(&rect(cur_src)));
                vc.VideoProcessorSetStreamDestRect(vp, 1, BOOL::from(true), Some(&rect(cur_dst)));
                vc.VideoProcessorSetStreamSourceRect(
                    vp,
                    0,
                    BOOL::from(true),
                    Some(&rect(patch_in)),
                );
                vc.VideoProcessorSetStreamDestRect(vp, 0, BOOL::from(true), Some(&rect(patch_out)));
                vc.VideoProcessorSetOutputTargetRect(vp, BOOL::from(true), Some(&rect(patch_out)));
            }
            let drawn = self.blt(&output_view, Some(input_view), Some(cursor_view));
            self.set_full_rects();
            // The frame itself is fine without the cursor: count, don't fail.
            if drawn.is_err() {
                self.cursor_errors += 1;
            }
        }
        Ok(())
    }

    /// One `VideoProcessorBlt` with stream 0 and, if given, the cursor.
    fn blt(
        &self,
        output: &ID3D11VideoProcessorOutputView,
        input: Option<ID3D11VideoProcessorInputView>,
        cursor: Option<ID3D11VideoProcessorInputView>,
    ) -> Result<(), ConvertError> {
        let count = if cursor.is_some() { 2 } else { 1 };
        let streams = [stream(input), stream(cursor)];
        // SAFETY: valid processor and views; the first `count` streams are enabled.
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, output, 0, &streams[..count])
        };
        // Release the references we placed in the ManuallyDrop fields.
        for s in streams {
            drop(ManuallyDrop::into_inner(s.pInputSurface));
        }
        result.ctx("VideoProcessorBlt")
    }

    fn input_view(
        &mut self,
        tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, ConvertError> {
        if let Some(v) = self.inputs.get(tex, 0) {
            return Ok(v.clone());
        }
        let view = self.create_input_view(tex)?;
        Ok(self.inputs.insert(tex, 0, view).clone())
    }

    fn create_input_view(
        &self,
        tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, ConvertError> {
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        let resource: ID3D11Resource = tex.cast().ctx("texture as resource")?;
        // SAFETY: valid resource and enumerator; desc and out-pointer live for the call.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &resource,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .ctx("CreateVideoProcessorInputView")?;
        view.ok_or(ConvertError::Unsupported("input view (null)"))
    }

    fn output_view(
        &mut self,
        tex: &ID3D11Texture2D,
        sub: u32,
    ) -> Result<ID3D11VideoProcessorOutputView, ConvertError> {
        if let Some(v) = self.outputs.get(tex, sub) {
            return Ok(v.clone());
        }
        let mut td = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; td is a valid out-pointer.
        unsafe { tex.GetDesc(&mut td) };
        let desc = if td.ArraySize > 1 {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                        MipSlice: 0,
                        FirstArraySlice: sub,
                        ArraySize: 1,
                    },
                },
            }
        } else {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            }
        };
        let mut view = None;
        let resource: ID3D11Resource = tex.cast().ctx("texture as resource")?;
        // SAFETY: valid resource and enumerator; desc and out-pointer live for the call.
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &resource,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .ctx("CreateVideoProcessorOutputView")?;
        let view = view.ok_or(ConvertError::Unsupported("output view (null)"))?;
        Ok(self.outputs.insert(tex, sub, view).clone())
    }
}

fn check_format(
    e: &ID3D11VideoProcessorEnumerator,
    format: DXGI_FORMAT,
    needed: u32,
    what: &'static str,
) -> Result<(), ConvertError> {
    // SAFETY: valid enumerator.
    let flags = unsafe { e.CheckVideoProcessorFormat(format) }.ctx("CheckVideoProcessorFormat")?;
    if flags & needed == 0 {
        return Err(ConvertError::Unsupported(what));
    }
    Ok(())
}

fn rotation(r: Rotation) -> D3D11_VIDEO_PROCESSOR_ROTATION {
    match r {
        Rotation::None => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
        Rotation::Rotate90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
        Rotation::Rotate180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
        Rotation::Rotate270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
    }
}

fn create_texture_like(
    device: &ID3D11Device,
    src: &ID3D11Texture2D,
) -> Result<ID3D11Texture2D, ConvertError> {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid texture; d is a valid out-pointer.
    unsafe { src.GetDesc(&mut d) };
    d.MipLevels = 1;
    d.ArraySize = 1;
    d.Usage = D3D11_USAGE_DEFAULT;
    d.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
    d.CPUAccessFlags = 0;
    d.MiscFlags = 0;
    create_texture(device, &d, "CreateTexture2D (copy fallback)")
}

fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
    context: &'static str,
) -> Result<ID3D11Texture2D, ConvertError> {
    let mut tex = None;
    // SAFETY: valid device; desc and out-pointer live for the call.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut tex)) }.ctx(context)?;
    tex.ok_or(ConvertError::Unsupported("CreateTexture2D returned null"))
}

/// An NV12 render-target texture the video processor can write and the
/// encoder can read. Allocate these up front, never per frame.
pub fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, ConvertError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    create_texture(device, &desc, "CreateTexture2D (NV12)")
}

/// Whether this driver ignores the output's limited range for the cursor
/// stream. NVIDIA's (seen on a 940MX) writes a white pointer as luma 255
/// instead of 235 although the rest of the picture is right. Asked of the
/// driver itself, with one tiny white pointer on black, because it may
/// differ between GPU generations. Runs once, before recording starts.
fn cursor_is_full_range(device: &ID3D11Device) -> Result<bool, ConvertError> {
    const SIZE: u32 = 128;
    const CURSOR: u32 = 32;
    let input = InputDesc {
        width: SIZE,
        height: SIZE,
        rotation: Rotation::None,
        crop: None,
    };
    let mut probe = VideoConverter::with_output(device, input, None, false)?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: SIZE,
        Height: SIZE,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let source = create_texture(device, &desc, "CreateTexture2D (cursor check)")?;
    let out = create_nv12_texture(device, SIZE, SIZE)?;
    probe.set_cursor_image(&[255; (CURSOR * CURSOR * 4) as usize], CURSOR, CURSOR)?;
    let corner = ((SIZE - CURSOR) / 2) as i32;
    probe.convert(&source, &out, 0, Some((corner, corner)))?;
    let nv12 = read_nv12(device, &out, 0, SIZE, SIZE)?;
    let luma = nv12[(SIZE / 2 * SIZE + SIZE / 2) as usize];
    let full = luma > 245; // 235 is right, 255 is full range
    info!(white_pointer_luma = luma, full_range = full, "cursor range");
    Ok(full)
}

/// Maps full-range colour (0-255) to limited range (16-235); alpha stays.
fn squeeze_range(bgra: &[u8]) -> Vec<u8> {
    let squeeze = |c: u8| (16 + (u32::from(c) * 219 + 127) / 255) as u8;
    bgra.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [squeeze(p[0]), squeeze(p[1]), squeeze(p[2]), p[3]])
        .collect()
}

/// Copies one NV12 subresource to the CPU: for `--dump-frame` and the one
/// check before recording ([`cursor_is_full_range`]), never per frame.
/// This is the single place CPU readback is allowed. Returns tightly packed
/// NV12: `width*height` bytes of Y, then `width*height/2` of interleaved UV.
pub fn read_nv12(
    device: &ID3D11Device,
    src: &ID3D11Texture2D,
    subresource: u32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, ConvertError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let staging = create_texture(device, &desc, "CreateTexture2D (staging)")?;
    // SAFETY: valid device.
    let context = unsafe { device.GetImmediateContext() }.ctx("GetImmediateContext")?;
    let (w, h) = (width as usize, height as usize);
    let mut out = vec![0u8; w * h * 3 / 2];
    // SAFETY: same device; sizes and format match; Map/Unmap are paired and the
    // mapped rows are read strictly within RowPitch * (height * 3 / 2).
    unsafe {
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, src, subresource, None);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ctx("Map (debug dump)")?;
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        for row in 0..(h * 3 / 2) {
            let src_row = std::slice::from_raw_parts(base.add(row * pitch), w);
            out[row * w..(row + 1) * w].copy_from_slice(src_row);
        }
        context.Unmap(&staging, 0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squeezes_colour_but_not_alpha() {
        assert_eq!(
            squeeze_range(&[0, 128, 255, 255, 255, 0, 0, 0]),
            [16, 126, 235, 255, 235, 16, 16, 0]
        );
    }
}
