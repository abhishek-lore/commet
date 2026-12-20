use anyhow::{Context, Result};
use fast_image_resize as fr;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use std::io::Cursor;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

#[allow(dead_code)]
pub struct CapturedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub native_width: u32,
    pub native_height: u32,
    pub scaled_width: u32,
    pub scaled_height: u32,
}

pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    native_width: u32,
    native_height: u32,
    target_width: u32,
    target_height: u32,
    jpeg_quality: u8,
    resizer: fr::Resizer,
    // Pre-allocated buffers to eliminate per-frame heap allocations.
    rgb_buf: Vec<u8>,
    dst_image: fr::images::Image<'static>,
    jpeg_buf: Vec<u8>,
}

impl DxgiCapturer {
    pub fn new(target_width: u32, target_height: u32, jpeg_quality: u8) -> Result<Self> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];

        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Failed to create D3D11 hardware device")?;
        }

        let device = device.context("D3D11 device was null")?;
        let context = context.context("D3D11 device context was null")?;
        let duplication = Self::create_duplication(&device)?;

        let desc = unsafe { duplication.GetDesc() };
        let native_width = desc.ModeDesc.Width;
        let native_height = desc.ModeDesc.Height;

        let rgb_buf = vec![0u8; native_width as usize * native_height as usize * 3];
        let dst_image = fr::images::Image::new(target_width, target_height, fr::PixelType::U8x3);
        let jpeg_buf = Vec::with_capacity(128 * 1024);

        Ok(Self {
            device,
            context,
            duplication,
            staging: None,
            native_width,
            native_height,
            target_width,
            target_height,
            jpeg_quality: jpeg_quality.clamp(10, 100),
            resizer: fr::Resizer::new(),
            rgb_buf,
            dst_image,
            jpeg_buf,
        })
    }

    fn create_duplication(device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
        unsafe {
            let dxgi_device: IDXGIDevice = device.cast().context("Cast to IDXGIDevice")?;
            let adapter = dxgi_device.GetAdapter().context("Get DXGI adapter")?;
            let output = adapter.EnumOutputs(0).context("Enumerate primary DXGI output")?;
            let output1: IDXGIOutput1 = output.cast().context("Cast to IDXGIOutput1")?;
            output1
                .DuplicateOutput(device)
                .context("DuplicateOutput failed (ensure desktop session is active)")
        }
    }

    fn ensure_staging(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        if let Some(tex) = &self.staging {
            return Ok(tex.clone());
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .context("CreateTexture2D staging failed")?;
        }
        let tex = staging.context("Staging texture was null")?;
        self.staging = Some(tex.clone());
        Ok(tex)
    }

    /// Captures the latest frame if the screen changed within `timeout_ms`.
    /// Returns `Ok(None)` when no new frame was produced (zero-waste idle skip).
    pub fn capture_jpeg(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;

        let acquire_res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };

        if let Err(err) = acquire_res {
            if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if err.code() == DXGI_ERROR_ACCESS_LOST {
                self.staging = None;
                self.duplication = Self::create_duplication(&self.device)?;
                return Ok(None);
            }
            return Err(err).context("AcquireNextFrame failed");
        }

        // Always release the DXGI frame before returning.
        let copy_result = (|| -> Result<()> {
            let res = resource.context("Acquired DXGI resource was null")?;
            let frame_tex: ID3D11Texture2D = res.cast().context("Cast resource to ID3D11Texture2D")?;
            let staging = self.ensure_staging(self.native_width, self.native_height)?;

            unsafe {
                self.context.CopyResource(&staging, &frame_tex);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("Map staging texture failed")?;
            }

            let w = self.native_width as usize;
            let h = self.native_height as usize;
            let pitch = mapped.RowPitch as usize;
            let needed = w * h * 3;
            if self.rgb_buf.len() != needed {
                self.rgb_buf.resize(needed, 0);
            }

            unsafe {
                let src_base = mapped.pData as *const u8;
                for y in 0..h {
                    let row = std::slice::from_raw_parts(src_base.add(y * pitch), w * 4);
                    let dst_row = &mut self.rgb_buf[y * w * 3..(y + 1) * w * 3];
                    for x in 0..w {
                        // BGRA -> RGB
                        dst_row[x * 3] = row[x * 4 + 2];
                        dst_row[x * 3 + 1] = row[x * 4 + 1];
                        dst_row[x * 3 + 2] = row[x * 4];
                    }
                }
                self.context.Unmap(&staging, 0);
            }

            Ok(())
        })();

        unsafe {
            let _ = self.duplication.ReleaseFrame();
        }

        copy_result?;

        let src_image = fr::images::ImageRef::new(
            self.native_width,
            self.native_height,
            &self.rgb_buf,
            fr::PixelType::U8x3,
        )
        .context("Create source image ref")?;

        let resize_opts = fr::ResizeOptions::new()
            .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear));
        self.resizer
            .resize(&src_image, &mut self.dst_image, Some(&resize_opts))
            .context("SIMD image resize failed")?;

        self.jpeg_buf.clear();
        {
            let mut cursor = Cursor::new(&mut self.jpeg_buf);
            let mut encoder = JpegEncoder::new_with_quality(&mut cursor, self.jpeg_quality);
            encoder
                .encode(
                    self.dst_image.buffer(),
                    self.target_width,
                    self.target_height,
                    ExtendedColorType::Rgb8,
                )
                .context("JPEG encode failed")?;
        }

        Ok(Some(CapturedFrame {
            jpeg_bytes: self.jpeg_buf.clone(),
            native_width: self.native_width,
            native_height: self.native_height,
            scaled_width: self.target_width,
            scaled_height: self.target_height,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn bench_capture_resolutions() {
        for (w, h) in [(1280, 720), (1024, 576), (800, 450)] {
            let mut cap = DxgiCapturer::new(w, h, 80).expect("DXGI init");
            let t0 = Instant::now();
            let frame = cap.capture_jpeg(250).expect("capture");
            let elapsed = t0.elapsed().as_millis();
            if let Some(f) = frame {
                println!(
                    "Resolution {w}x{h} (native {}x{}): {}ms, {} KB",
                    f.native_width,
                    f.native_height,
                    elapsed,
                    f.jpeg_bytes.len() / 1024
                );
            } else {
                println!("Resolution {w}x{h}: idle frame skipped in {elapsed}ms");
            }
        }
    }
}
