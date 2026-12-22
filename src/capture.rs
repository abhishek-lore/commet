use anyhow::{Context, Result};
use fast_image_resize as fr;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use std::io::Cursor;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;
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
    ///
    /// The first frame handed out right after `DuplicateOutput` is created is
    /// often entirely black (DWM hasn't composed the desktop into the
    /// duplication surface yet). Serving that frame made Step 1 of an agent run
    /// completely blind, so we re-acquire until real pixels arrive.
    pub fn capture_jpeg(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        const MAX_BLACK_RETRIES: usize = 6;

        for attempt in 0..MAX_BLACK_RETRIES {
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
                let frame_tex: ID3D11Texture2D =
                    res.cast().context("Cast resource to ID3D11Texture2D")?;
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

            // Retry internally when the capture surface is entirely black.
            if attempt + 1 < MAX_BLACK_RETRIES && !self.rgb_buf.iter().any(|&b| b > 2) {
                continue;
            }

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

            return Ok(Some(CapturedFrame {
                jpeg_bytes: self.jpeg_buf.clone(),
                native_width: self.native_width,
                native_height: self.native_height,
                scaled_width: self.target_width,
                scaled_height: self.target_height,
            }));
        }

        Ok(None)
    }
}

/// Snapshot of the latest change-gated desktop frame (seq increments on every new frame).
#[derive(Clone)]
#[allow(dead_code)]
pub struct FrameSnapshot {
    pub jpeg_bytes: Vec<u8>,
    pub seq: u64,
    pub captured_at: Instant,
}

struct StreamState {
    latest: Option<FrameSnapshot>,
    seq: u64,
}

/// Continuous live desktop stream: captures at up to `fps` but only publishes a
/// new frame when the screen actually changed, plus a 1.5s heartbeat so the model
/// always gets a fresh observation without wasting tokens on duplicate frames.
pub struct ContinuousFrameStream {
    state: Arc<Mutex<StreamState>>,
    running: Arc<AtomicBool>,
}

impl ContinuousFrameStream {
    pub fn start(target_width: u32, target_height: u32, jpeg_quality: u8, fps: u64) -> Self {
        const HEARTBEAT: Duration = Duration::from_millis(1500);
        let state = Arc::new(Mutex::new(StreamState {
            latest: None,
            seq: 0,
        }));
        let running = Arc::new(AtomicBool::new(true));
        let thread_state = Arc::clone(&state);
        let thread_running = Arc::clone(&running);
        let interval = Duration::from_millis((1000 / fps.max(1)).max(40));

        std::thread::spawn(move || {
            let mut cap: Option<DxgiCapturer> = None;
            let mut last_signature: Option<u64> = None;
            let mut last_emit = Instant::now();
            let mut last_jpeg: Option<Vec<u8>> = None;
            let mut last_changed = false;

            while thread_running.load(Ordering::Relaxed) {
                if cap.is_none() {
                    match DxgiCapturer::new(target_width, target_height, jpeg_quality) {
                        Ok(c) => cap = Some(c),
                        Err(err) => {
                            warn!("Continuous capture init failed: {err}");
                            std::thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    }
                }

                match cap.as_mut().unwrap().capture_jpeg(100) {
                    Ok(Some(frame)) => {
                        let signature = frame_signature(&frame.jpeg_bytes);
                        let now = Instant::now();
                        last_changed = last_signature != Some(signature);
                        if last_changed || now.duration_since(last_emit) >= HEARTBEAT {
                            if let Ok(mut guard) = thread_state.lock() {
                                guard.seq = guard.seq.wrapping_add(1);
                                guard.latest = Some(FrameSnapshot {
                                    jpeg_bytes: frame.jpeg_bytes.clone(),
                                    seq: guard.seq,
                                    captured_at: now,
                                });
                            }
                            last_signature = Some(signature);
                            last_emit = now;
                        }
                        last_jpeg = Some(frame.jpeg_bytes);
                    }
                    Ok(None) => {
                        // Idle desktop: re-emit the last frame as a heartbeat so live
                        // sessions still know what the screen looks like + elapsed time.
                        let now = Instant::now();
                        if now.duration_since(last_emit) >= HEARTBEAT {
                            if let (Some(jpeg), Ok(mut guard)) = (&last_jpeg, thread_state.lock()) {
                                guard.seq = guard.seq.wrapping_add(1);
                                guard.latest = Some(FrameSnapshot {
                                    jpeg_bytes: jpeg.clone(),
                                    seq: guard.seq,
                                    captured_at: now,
                                });
                                last_emit = now;
                            }
                        }
                    }
                    Err(err) => {
                        warn!("Continuous capture failed, reinitializing: {err}");
                        cap = None;
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                }
                // When the screen changes every capture, pace to target fps; when idle,
                // the blocking AcquireNextFrame timeout already paces us.
                if last_changed {
                    std::thread::sleep(interval);
                }
            }
        });

        Self { state, running }
    }

    pub fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.state.lock().ok().and_then(|g| g.latest.clone())
    }

    pub fn latest_jpeg(&self) -> Option<Vec<u8>> {
        self.latest_frame().map(|f| f.jpeg_bytes)
    }

    pub fn latest_seq(&self) -> u64 {
        self.state.lock().ok().map(|g| g.seq).unwrap_or(0)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

fn frame_signature(jpeg_bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    jpeg_bytes.hash(&mut hasher);
    hasher.finish()
}

impl Drop for ContinuousFrameStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn first_capture_skips_black_frame() {
        let mut cap = DxgiCapturer::new(1280, 720, 80).expect("DXGI init");
        let t0 = Instant::now();
        let frame = cap
            .capture_jpeg(250)
            .expect("capture")
            .expect("a frame should be available");
        let decoded = image::load_from_memory(&frame.jpeg_bytes)
            .expect("decode first frame")
            .to_rgb8();
        assert!(
            decoded
                .pixels()
                .any(|p| p[0] > 8 || p[1] > 8 || p[2] > 8),
            "first frame is still entirely black"
        );
        println!(
            "first frame: {}ms, {} KB",
            t0.elapsed().as_millis(),
            frame.jpeg_bytes.len() / 1024
        );
    }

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
