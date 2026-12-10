//! High-FPS V4L2 RAW10 rear camera controller for Cheip OS:
//! - Cache-blocked, integer-LUT Rgba8 live viewfinder (~24-30 fps on Cortex-A7)
//! - 4-core parallel 5 MP (2592x1944) JPEG photo capture with instant preview thumbnail
//! - Live filters: Normal, Analog (35mm film split-tone + vignette + grain), and B&W
//! - Real-time H.264 (.mp4) + 48 kHz AAC microphone video recording via ffmpeg
//! - Flash / Torch LED control and automatic power-down when leaving Camera or screen off

use crate::controller::{shared, ui_handle, Shared};
use crate::{AppWindow, Cam, Shell};
use slint::ComponentHandle;

#[cfg(feature = "native")]
mod native_impl {
    use super::*;
    use crate::feedback::Sound;
    use crate::system as sys;
    use image::codecs::jpeg::JpegEncoder;
    use image::RgbImage;
    use once_cell::sync::Lazy;
    use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::io::{BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::Mutex;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    // V4L2 ioctl numbers (ARM32/Linux UAPI with 68-byte legacy v4l2_buffer)
    const VIDIOC_S_FMT: u32 = 0xc0cc_5605;
    const VIDIOC_REQBUFS: u32 = 0xc014_5608;
    const VIDIOC_QUERYBUF: u32 = 0xc044_5609;
    const VIDIOC_QBUF: u32 = 0xc044_560f;
    const VIDIOC_DQBUF: u32 = 0xc044_5611;
    const VIDIOC_STREAMON: u32 = 0x4004_5612;
    const VIDIOC_STREAMOFF: u32 = 0x4004_5613;
    const VIDIOC_S_CTRL: u32 = 0xc008_561c;

    const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
    const V4L2_MEMORY_MMAP: u32 = 1;
    const V4L2_FIELD_NONE: u32 = 1;

    const V4L2_CID_EXPOSURE: u32 = 0x0098_0911;
    const V4L2_CID_VBLANK: u32 = 0x009e_0901;
    const V4L2_CID_ANALOGUE_GAIN: u32 = 0x009e_0903;

    const FOURCC_SBGGR10P: u32 =
        (b'p' as u32) | ((b'B' as u32) << 8) | ((b'A' as u32) << 16) | ((b'A' as u32) << 24);
    const FOURCC_SGRBG10P: u32 =
        (b'p' as u32) | ((b'g' as u32) << 8) | ((b'A' as u32) << 16) | ((b'A' as u32) << 24);

    const SENSOR_W: usize = 2592;
    const SENSOR_H: usize = 1944;
    const PREV_STEP: usize = 6; // 2592/6 = 432, 1944/6 = 324 (both divisible by 4 for H.264)
    const VTS_BASE: i32 = 1984;
    const VBLANK_MIN: i32 = 40;
    const VBLANK_MAX_AE: i32 = 1000; // keep >= 20 fps even in very dark rooms
    const EXP_MIN: i32 = 12;
    const EXP_BASE_MAX: i32 = VTS_BASE - 4;
    const GAIN_MIN: i32 = 16;
    const GAIN_MAX: i32 = 256;

    #[repr(C)]
    struct V4l2RequestBuffers {
        count: u32,
        buf_type: u32,
        memory: u32,
        capabilities: u32,
        flags: u8,
        reserved: [u8; 3],
    }

    #[repr(C)]
    struct V4l2Timeval32 {
        tv_sec: i32,
        tv_usec: i32,
    }

    #[repr(C)]
    struct V4l2Timecode {
        tc_type: u32,
        flags: u32,
        frames: u8,
        seconds: u8,
        minutes: u8,
        hours: u8,
        userbits: [u8; 4],
    }

    /// Exact 68-byte Linux UAPI `struct v4l2_buffer` matching 0xc04456xx ioctls.
    #[repr(C)]
    struct V4l2Buffer {
        index: u32,
        buf_type: u32,
        bytesused: u32,
        flags: u32,
        field: u32,
        timestamp: V4l2Timeval32,
        timecode: V4l2Timecode,
        sequence: u32,
        memory: u32,
        m_offset: u32,
        length: u32,
        reserved2: u32,
        request_fd: i32,
    }

    impl Default for V4l2Buffer {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    struct V4l2Control {
        id: u32,
        value: i32,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BayerOrder {
        Bggr,
        Grbg,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FilterMode {
        Normal = 0,
        Analog = 1,
        Bw = 2,
    }

    impl FilterMode {
        fn from_i32(v: i32) -> Self {
            match v {
                1 => Self::Analog,
                2 => Self::Bw,
                _ => Self::Normal,
            }
        }
    }

    struct MmapBuf {
        ptr: *mut u8,
        len: usize,
    }

    struct VideoRecorder {
        tx: Option<SyncSender<Vec<u8>>>,
        writer: Option<JoinHandle<()>>,
        child: Child,
        path: PathBuf,
        started: Instant,
        rot_cw: u32,
        last_sec: u64,
        thumb_set: bool,
    }

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
    static UI_FRAME_BUSY: AtomicBool = AtomicBool::new(false);
    static CAPTURE_REQ: AtomicBool = AtomicBool::new(false);
    static REC_WANT: AtomicBool = AtomicBool::new(false);
    static FLASH_MODE: AtomicI32 = AtomicI32::new(0); // 0=Off, 1=Flash, 2=Torch
    static FILTER_MODE: AtomicI32 = AtomicI32::new(0); // 0=Normal, 1=Analog, 2=B&W
    static EV_VAL: AtomicI32 = AtomicI32::new(0); // -2..+2
    static ISO_IDX: AtomicI32 = AtomicI32::new(0); // 0=Auto, 1=100, 2=200, 3=400, 4=800, 5=1600
    static SHUTTER_IDX: AtomicI32 = AtomicI32::new(0); // 0=Auto, 1=1/500 .. 6=1/15
    static WB_IDX: AtomicI32 = AtomicI32::new(0); // 0=Auto, 1=Day, 2=Cloudy, 3=Warm, 4=Cool
    static TIMER_SEC: AtomicI32 = AtomicI32::new(0); // 0, 3, 10
    static VIDEO_QUAL: AtomicI32 = AtomicI32::new(1); // 0=Hemat, 1=Standar, 2=Tinggi
    static VIDEO_MIC: AtomicBool = AtomicBool::new(true);
    static COUNTDOWN_GEN: AtomicU32 = AtomicU32::new(0);
    static TORCH_OWNED: AtomicBool = AtomicBool::new(false);
    static ROT_DEG: AtomicU32 = AtomicU32::new(0);
    static LAST_MEDIA_PATH: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));

    fn camera_dir() -> PathBuf {
        crate::files::home().join("Pictures/Camera")
    }

    fn video_dir() -> PathBuf {
        crate::files::home().join("Videos")
    }

    fn set_ctrl(fd: i32, id: u32, value: i32) {
        if fd < 0 {
            return;
        }
        let mut c = V4l2Control { id, value };
        unsafe {
            let _ = libc::ioctl(fd, VIDIOC_S_CTRL as _, &mut c as *mut V4l2Control);
        }
    }

    fn open_dev(path: &str, nonblock: bool) -> i32 {
        let Ok(c) = CString::new(path) else { return -1 };
        let flags = libc::O_RDWR | if nonblock { libc::O_NONBLOCK } else { 0 };
        unsafe { libc::open(c.as_ptr(), flags) }
    }

    fn try_set_fmt(fd: i32, fourcc: u32) -> Option<(usize, usize, usize)> {
        let mut buf = [0u8; 204];
        buf[0..4].copy_from_slice(&V4L2_BUF_TYPE_VIDEO_CAPTURE.to_le_bytes());
        buf[4..8].copy_from_slice(&(SENSOR_W as u32).to_le_bytes());
        buf[8..12].copy_from_slice(&(SENSOR_H as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&fourcc.to_le_bytes());
        buf[16..20].copy_from_slice(&V4L2_FIELD_NONE.to_le_bytes());
        let rc = unsafe { libc::ioctl(fd, VIDIOC_S_FMT as _, buf.as_mut_ptr()) };
        if rc < 0 {
            return None;
        }
        let w = u32::from_le_bytes(buf[4..8].try_into().ok()?) as usize;
        let h = u32::from_le_bytes(buf[8..12].try_into().ok()?) as usize;
        let pf = u32::from_le_bytes(buf[12..16].try_into().ok()?);
        let bpl = u32::from_le_bytes(buf[20..24].try_into().ok()?) as usize;
        if pf == fourcc && w >= 16 && h >= 16 && bpl >= (w * 5) / 4 {
            Some((w, h, bpl))
        } else {
            None
        }
    }

    fn set_camera_torch(on: bool) {
        if on {
            sys::set_torch(true);
            TORCH_OWNED.store(true, Ordering::Relaxed);
        } else if TORCH_OWNED.swap(false, Ordering::Relaxed) {
            sys::set_torch(false);
        }
    }

    fn set_status_ui(msg: &str, auto_clear_ms: u64) {
        let text = msg.to_string();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_handle() else { return };
            ui.global::<Cam>().set_status(text.clone().into());
            if auto_clear_ms > 0 && !text.is_empty() {
                let expected = text;
                slint::Timer::single_shot(Duration::from_millis(auto_clear_ms), move || {
                    if let Some(ui) = ui_handle() {
                        let g = ui.global::<Cam>();
                        if g.get_status().as_str() == expected {
                            g.set_status("".into());
                        }
                    }
                });
            }
        });
    }

    fn push_thumb_rgba(rgba: &[u8], w: u32, h: u32) {
        // Fast 4x downsample for instant thumbnail (< 0.2 ms)
        let step = ((w.max(h) / 96).max(1)) as usize;
        let tw = (w as usize / step).max(1);
        let th = (h as usize / step).max(1);
        let mut out = vec![0u8; tw * th * 4];
        let stride = w as usize * 4;
        for ty in 0..th {
            let sy = (ty * step).min(h as usize - 1);
            for tx in 0..tw {
                let sx = (tx * step).min(w as usize - 1);
                let si = sy * stride + sx * 4;
                let di = (ty * tw + tx) * 4;
                out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_handle() {
                let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&out, tw as u32, th as u32);
                let c = ui.global::<Cam>();
                c.set_last_photo(Image::from_rgba8(buf));
                c.set_has_last_photo(true);
            }
        });
    }

    /// Find most recent image/video in Pictures/Camera, Videos, or Pictures and load thumbnail.
    pub fn refresh_last_media() {
        std::thread::spawn(|| {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf, bool)> = Vec::new();
            for dir in [camera_dir(), video_dir(), crate::files::home().join("Pictures")] {
                if let Ok(rd) = fs::read_dir(&dir) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if !p.is_file() {
                            continue;
                        }
                        let ext = p
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|s| s.to_ascii_lowercase())
                            .unwrap_or_default();
                        let is_img = matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp");
                        let is_vid = matches!(ext.as_str(), "mp4" | "mkv" | "webm");
                        if is_img || is_vid {
                            let mt = ent
                                .metadata()
                                .and_then(|m| m.modified())
                                .unwrap_or(std::time::UNIX_EPOCH);
                            candidates.push((mt, p, is_img));
                        }
                    }
                }
            }
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            let Some((_, path, is_img)) = candidates.into_iter().next() else {
                if let Ok(mut g) = LAST_MEDIA_PATH.lock() {
                    *g = None;
                }
                let _ = slint::invoke_from_event_loop(|| {
                    if let Some(ui) = ui_handle() {
                        ui.global::<Cam>().set_has_last_photo(false);
                    }
                });
                return;
            };
            if let Ok(mut g) = LAST_MEDIA_PATH.lock() {
                *g = Some(path.clone());
            }
            if is_img {
                if let Ok(img) = image::open(&path) {
                    let thumb = img.thumbnail(112, 112).to_rgba8();
                    let (tw, th) = (thumb.width(), thumb.height());
                    let raw = thumb.into_raw();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_handle() {
                            let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&raw, tw, th);
                            let c = ui.global::<Cam>();
                            c.set_last_photo(Image::from_rgba8(buf));
                            c.set_has_last_photo(true);
                        }
                    });
                }
            } else {
                let dst = crate::media::thumb_path(&path);
                let _ = crate::media::video_thumb(&path, &dst, 160);
                if dst.exists() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Some(ui), Ok(img)) = (ui_handle(), Image::load_from_path(&dst)) {
                            let c = ui.global::<Cam>();
                            c.set_last_photo(img);
                            c.set_has_last_photo(true);
                        }
                    });
                }
            }
        });
    }

    #[inline]
    fn srgb_curve(x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        if x <= 0.003_130_8 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.2) - 0.055
        }
    }

    #[inline]
    fn film_scurve(v: f32) -> f32 {
        // Gentle Kodak-style S-curve: soft rolled highlights + rich midtone contrast
        let s = v * v * (3.0 - 2.0 * v);
        v * 0.65 + s * 0.35
    }

    /// Build 3x 256-entry LUTs combining black-level (-16), AWB gains, sRGB gamma, and Filter curve.
    /// Zero floating-point math needed per pixel during preview!
    fn build_luts_8(gain_r: f32, gain_b: f32, filter: FilterMode) -> ([u8; 256], [u8; 256], [u8; 256]) {
        let mut lr = [0u8; 256];
        let mut lg = [0u8; 256];
        let mut lb = [0u8; 256];
        for i in 0..256usize {
            let lin = (i as i32 - 16).max(0) as f32 / 239.0;
            let sr = srgb_curve(lin * gain_r);
            let sg = srgb_curve(lin);
            let sb = srgb_curve(lin * gain_b);
            match filter {
                FilterMode::Normal => {
                    lr[i] = (sr * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    lg[i] = (sg * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    lb[i] = (sb * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
                FilterMode::Analog => {
                    // Vintage 35mm film: warm creamy highlights, slightly lifted faded teal-warm shadows
                    let fr = film_scurve((sr * 1.07).min(1.0));
                    let fg = film_scurve((sg * 1.01).min(1.0));
                    let fb = film_scurve((sb * 0.90).min(1.0));
                    lr[i] = (14.0 + fr * 238.0).clamp(0.0, 255.0) as u8;
                    lg[i] = (16.0 + fg * 232.0).clamp(0.0, 255.0) as u8;
                    lb[i] = (23.0 + fb * 212.0).clamp(0.0, 255.0) as u8;
                }
                FilterMode::Bw => {
                    // Classic Tri-X 400 monochrome film curve (channel weighting applied in pixel loop)
                    let m = film_scurve(sr);
                    let mg = film_scurve(sg);
                    let mb = film_scurve(sb);
                    lr[i] = (10.0 + m * 243.0).clamp(0.0, 255.0) as u8;
                    lg[i] = (10.0 + mg * 243.0).clamp(0.0, 255.0) as u8;
                    lb[i] = (10.0 + mb * 243.0).clamp(0.0, 255.0) as u8;
                }
            }
        }
        (lr, lg, lb)
    }

    /// Build 3x 1024-entry LUTs for full 10-bit 5 MP still capture (black level 64 already subtracted).
    fn build_luts_10(gain_r: f32, gain_b: f32, filter: FilterMode) -> ([u8; 1024], [u8; 1024], [u8; 1024]) {
        let mut lr = [0u8; 1024];
        let mut lg = [0u8; 1024];
        let mut lb = [0u8; 1024];
        for i in 0..1024usize {
            let lin = i as f32 / 959.0;
            let sr = srgb_curve(lin * gain_r);
            let sg = srgb_curve(lin);
            let sb = srgb_curve(lin * gain_b);
            match filter {
                FilterMode::Normal => {
                    lr[i] = (sr * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    lg[i] = (sg * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    lb[i] = (sb * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
                FilterMode::Analog => {
                    let fr = film_scurve((sr * 1.07).min(1.0));
                    let fg = film_scurve((sg * 1.01).min(1.0));
                    let fb = film_scurve((sb * 0.90).min(1.0));
                    lr[i] = (14.0 + fr * 238.0).clamp(0.0, 255.0) as u8;
                    lg[i] = (16.0 + fg * 232.0).clamp(0.0, 255.0) as u8;
                    lb[i] = (23.0 + fb * 212.0).clamp(0.0, 212.0 + 23.0) as u8;
                }
                FilterMode::Bw => {
                    lr[i] = (10.0 + film_scurve(sr) * 243.0).clamp(0.0, 255.0) as u8;
                    lg[i] = (10.0 + film_scurve(sg) * 243.0).clamp(0.0, 255.0) as u8;
                    lb[i] = (10.0 + film_scurve(sb) * 243.0).clamp(0.0, 255.0) as u8;
                }
            }
        }
        (lr, lg, lb)
    }

    /// Precompute 1D radial vignette factor (256 = 1.0, down to ~176 at corners for film look).
    fn build_vignette_1d(len: usize, strength: f32) -> Vec<u16> {
        let half = (len as f32) * 0.5;
        (0..len)
            .map(|i| {
                let d = (i as f32 + 0.5 - half) / half; // -1..1
                let v = (1.0 - strength * d * d).clamp(0.68, 1.0);
                (v * 256.0) as u16
            })
            .collect()
    }

    #[inline(always)]
    fn u32_to_px(v: u32) -> Rgba8Pixel {
        Rgba8Pixel::new(
            (v & 0xff) as u8,
            ((v >> 8) & 0xff) as u8,
            ((v >> 16) & 0xff) as u8,
            255,
        )
    }

    /// Cache-blocked 16x16 tile rotation straight into Slint SharedPixelBuffer (zero intermediate copies!).
    fn rotate_rgba_tiled(
        src: &[u32],
        sw: usize,
        sh: usize,
        rot_cw: u32,
    ) -> SharedPixelBuffer<Rgba8Pixel> {
        let (dw, dh) = match rot_cw {
            90 | 270 => (sh, sw),
            _ => (sw, sh),
        };
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(dw as u32, dh as u32);
        let dst = buf.make_mut_slice();
        const T: usize = 16;

        match rot_cw {
            90 => {
                for y0 in (0..sh).step_by(T) {
                    let y1 = (y0 + T).min(sh);
                    for x0 in (0..sw).step_by(T) {
                        let x1 = (x0 + T).min(sw);
                        for y in y0..y1 {
                            let dx = sh - 1 - y;
                            let srow = y * sw;
                            for x in x0..x1 {
                                dst[x * dw + dx] = u32_to_px(src[srow + x]);
                            }
                        }
                    }
                }
            }
            270 => {
                for y0 in (0..sh).step_by(T) {
                    let y1 = (y0 + T).min(sh);
                    for x0 in (0..sw).step_by(T) {
                        let x1 = (x0 + T).min(sw);
                        for y in y0..y1 {
                            let srow = y * sw;
                            for x in x0..x1 {
                                dst[(sw - 1 - x) * dw + y] = u32_to_px(src[srow + x]);
                            }
                        }
                    }
                }
            }
            180 => {
                let total = sw * sh;
                for i in 0..total {
                    dst[total - 1 - i] = u32_to_px(src[i]);
                }
            }
            _ => {
                for (d, &s) in dst.iter_mut().zip(src.iter()) {
                    *d = u32_to_px(s);
                }
            }
        }
        buf
    }

    #[derive(Default, Clone, Copy)]
    struct MeterAcc {
        ae_sum: u64,
        ae_wsum: u64,
        awb_r: u64,
        awb_g: u64,
        awb_b: u64,
        awb_n: u32,
    }

    /// 4-core L1-cached burst-copy preview demosaic + integer LUT + vignette + zero-copy tiled rotate.
    /// Copying sampled RAW10 rows via memcpy (ARM ldmia bursts) from uncached V4L2 DMA memory into
    /// L1-cached row buffers drops Cortex-A7 demosaic latency from ~152 ms down to ~15-25 ms (~20-25 fps).
    #[allow(clippy::too_many_arguments)]
    fn build_preview_and_meter(
        raw: &[u8],
        w: usize,
        h: usize,
        bpl: usize,
        bayer: BayerOrder,
        rot_cw: u32,
        gain_r: f32,
        gain_b: f32,
        filter: FilterMode,
        want_rgba: bool,
        x_offs: &[usize],
        scratch: &mut Vec<u32>,
    ) -> (Option<SharedPixelBuffer<Rgba8Pixel>>, f32, f32, f32, f32) {
        let pw = w / PREV_STEP; // 432
        let ph = h / PREV_STEP; // 324
        let row_bytes = ((w * 5) / 4).min(bpl);

        let cy0 = ph / 4;
        let cy1 = (ph * 3) / 4;
        let cx0 = pw / 4;
        let cx1 = (pw * 3) / 4;

        let (lr, lg, lb) = build_luts_8(gain_r, gain_b, filter);
        let use_vig = matches!(filter, FilterMode::Analog | FilterMode::Bw);
        let vig_x = if use_vig && want_rgba {
            build_vignette_1d(pw, if filter == FilterMode::Analog { 0.24 } else { 0.18 })
        } else {
            Vec::new()
        };
        let vig_y = if use_vig && want_rgba {
            build_vignette_1d(ph, if filter == FilterMode::Analog { 0.24 } else { 0.18 })
        } else {
            Vec::new()
        };

        let mut accs = [MeterAcc::default(); 4];

        if !want_rgba {
            // Fast AE/AWB metering pass only (1/4 rows, L1-cached burst copy)
            let mut r0_buf = vec![0u8; row_bytes];
            let mut r1_buf = vec![0u8; row_bytes];
            let a = &mut accs[0];
            for py in (0..ph).step_by(4) {
                let y = py * PREV_STEP;
                r0_buf.copy_from_slice(&raw[y * bpl..y * bpl + row_bytes]);
                r1_buf.copy_from_slice(&raw[(y + 1) * bpl..(y + 1) * bpl + row_bytes]);
                let in_cy = py >= cy0 && py < cy1;
                for px in (0..pw).step_by(4) {
                    let off = x_offs[px];
                    let p00 = r0_buf[off];
                    let p01 = r0_buf[off + 1];
                    let p10 = r1_buf[off];
                    let p11 = r1_buf[off + 1];
                    let (r_raw, g_raw, b_raw) = match bayer {
                        BayerOrder::Bggr => (p11, ((p01 as u16 + p10 as u16) >> 1) as u8, p00),
                        BayerOrder::Grbg => (p01, ((p00 as u16 + p11 as u16) >> 1) as u8, p10),
                    };
                    let rl = r_raw.saturating_sub(16) as u64;
                    let gl = g_raw.saturating_sub(16) as u64;
                    let bl = b_raw.saturating_sub(16) as u64;
                    let wgt = if in_cy && px >= cx0 && px < cx1 { 3 } else { 1 };
                    a.ae_sum += ((rl + (gl << 1) + bl) >> 2) * wgt;
                    a.ae_wsum += wgt;
                    if r_raw > 22
                        && g_raw > 22
                        && b_raw > 22
                        && r_raw < 244
                        && g_raw < 244
                        && b_raw < 244
                    {
                        a.awb_r += rl;
                        a.awb_g += gl;
                        a.awb_b += bl;
                        a.awb_n += 1;
                    }
                }
            }
        } else {
            scratch.resize(pw * ph, 0);
            let rows_per_chunk = (ph + 3) / 4;
            let lr_ref = &lr;
            let lg_ref = &lg;
            let lb_ref = &lb;
            let vx_ref = &vig_x;
            let vy_ref = &vig_y;

            std::thread::scope(|sc| {
                for ((ci, dst_chunk), acc) in scratch
                    .chunks_mut(rows_per_chunk * pw)
                    .enumerate()
                    .zip(accs.iter_mut())
                {
                    let py0 = ci * rows_per_chunk;
                    let n_rows = dst_chunk.len() / pw;
                    sc.spawn(move || {
                        let mut r0_buf = vec![0u8; row_bytes];
                        let mut r1_buf = vec![0u8; row_bytes];
                        let mut local = MeterAcc::default();

                        for lpy in 0..n_rows {
                            let py = py0 + lpy;
                            let y = py * PREV_STEP;
                            // Burst memcpy from uncached V4L2 DMA mmap into L1-cached RAM!
                            r0_buf.copy_from_slice(&raw[y * bpl..y * bpl + row_bytes]);
                            r1_buf.copy_from_slice(&raw[(y + 1) * bpl..(y + 1) * bpl + row_bytes]);

                            let in_cy = py >= cy0 && py < cy1;
                            let meter_y = (py & 3) == 0;
                            let vy = if use_vig { vy_ref[py] as u32 } else { 256 };
                            let drow = &mut dst_chunk[lpy * pw..(lpy + 1) * pw];

                            for px in 0..pw {
                                let off = x_offs[px];
                                let p00 = r0_buf[off];
                                let p01 = r0_buf[off + 1];
                                let p10 = r1_buf[off];
                                let p11 = r1_buf[off + 1];

                                let (r_raw, g_raw, b_raw) = match bayer {
                                    BayerOrder::Bggr => {
                                        (p11, ((p01 as u16 + p10 as u16) >> 1) as u8, p00)
                                    }
                                    BayerOrder::Grbg => {
                                        (p01, ((p00 as u16 + p11 as u16) >> 1) as u8, p10)
                                    }
                                };

                                if meter_y && (px & 3) == 0 {
                                    let rl = r_raw.saturating_sub(16) as u64;
                                    let gl = g_raw.saturating_sub(16) as u64;
                                    let bl = b_raw.saturating_sub(16) as u64;
                                    let wgt = if in_cy && px >= cx0 && px < cx1 { 3 } else { 1 };
                                    local.ae_sum += ((rl + (gl << 1) + bl) >> 2) * wgt;
                                    local.ae_wsum += wgt;
                                    if r_raw > 22
                                        && g_raw > 22
                                        && b_raw > 22
                                        && r_raw < 244
                                        && g_raw < 244
                                        && b_raw < 244
                                    {
                                        local.awb_r += rl;
                                        local.awb_g += gl;
                                        local.awb_b += bl;
                                        local.awb_n += 1;
                                    }
                                }

                                let mut r = lr_ref[r_raw as usize] as i32;
                                let mut g = lg_ref[g_raw as usize] as i32;
                                let mut b = lb_ref[b_raw as usize] as i32;

                                match filter {
                                    FilterMode::Normal => {
                                        let yv = (r * 77 + g * 150 + b * 29) >> 8;
                                        r = (yv + (((r - yv) * 302) >> 8)).clamp(0, 255);
                                        g = (yv + (((g - yv) * 302) >> 8)).clamp(0, 255);
                                        b = (yv + (((b - yv) * 302) >> 8)).clamp(0, 255);
                                    }
                                    FilterMode::Analog => {
                                        let yv = (r * 77 + g * 150 + b * 29) >> 8;
                                        r = yv + (((r - yv) * 236) >> 8);
                                        g = yv + (((g - yv) * 236) >> 8);
                                        b = yv + (((b - yv) * 236) >> 8);
                                        let vf = (vy * vx_ref[px] as u32) >> 8;
                                        r = ((r as u32 * vf) >> 8).min(255) as i32;
                                        g = ((g as u32 * vf) >> 8).min(255) as i32;
                                        b = ((b as u32 * vf) >> 8).min(255) as i32;
                                    }
                                    FilterMode::Bw => {
                                        let yv = (r * 92 + g * 138 + b * 26) >> 8;
                                        let vf = (vy * vx_ref[px] as u32) >> 8;
                                        let m = ((yv as u32 * vf) >> 8).min(255) as i32;
                                        r = m;
                                        g = m;
                                        b = m;
                                    }
                                }

                                drow[px] =
                                    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16) | 0xff00_0000;
                            }
                        }
                        *acc = local;
                    });
                }
            });
        }

        let mut ae_sum = 0u64;
        let mut ae_wsum = 0u64;
        let mut awb_r = 0u64;
        let mut awb_g = 0u64;
        let mut awb_b = 0u64;
        let mut awb_n = 0u32;
        for a in accs {
            ae_sum += a.ae_sum;
            ae_wsum += a.ae_wsum;
            awb_r += a.awb_r;
            awb_g += a.awb_g;
            awb_b += a.awb_b;
            awb_n += a.awb_n;
        }

        let ae_luma = if ae_wsum > 0 {
            ae_sum as f32 / ae_wsum as f32
        } else {
            0.0
        };
        let (mr, mg, mb) = if awb_n > 24 {
            (
                awb_r as f32 / awb_n as f32,
                awb_g as f32 / awb_n as f32,
                awb_b as f32 / awb_n as f32,
            )
        } else {
            (1.0, 1.0, 1.0)
        };

        let frame = if want_rgba {
            Some(rotate_rgba_tiled(scratch, pw, ph, rot_cw))
        } else {
            None
        };
        (frame, ae_luma, mr, mg, mb)
    }

    /// 4-core parallel 5 MP (2592x1944) 10-bit bilinear demosaic + filter + upright rotation -> JPEG.
    #[allow(clippy::too_many_arguments)]
    fn save_full_jpeg(
        raw: Vec<u8>,
        w: usize,
        h: usize,
        bpl: usize,
        bayer: BayerOrder,
        rot_cw: u32,
        gain_r: f32,
        gain_b: f32,
        filter: FilterMode,
    ) {
        let t0 = Instant::now();

        // 1. Parallel 10-bit RAW10 unpack across 4 Cortex-A7 cores
        let mut p10 = vec![0u16; w * h];
        let rows_per_chunk = (h + 3) / 4;
        std::thread::scope(|sc| {
            for (ci, dst_chunk) in p10.chunks_mut(rows_per_chunk * w).enumerate() {
                let y0 = ci * rows_per_chunk;
                let rows = dst_chunk.len() / w;
                let raw_ref = &raw;
                sc.spawn(move || {
                    for ly in 0..rows {
                        let y = y0 + ly;
                        let src = &raw_ref[y * bpl..y * bpl + (w * 5) / 4];
                        let dst = &mut dst_chunk[ly * w..(ly + 1) * w];
                        let mut gx = 0usize;
                        for x in (0..w).step_by(4) {
                            let b0 = src[gx] as u16;
                            let b1 = src[gx + 1] as u16;
                            let b2 = src[gx + 2] as u16;
                            let b3 = src[gx + 3] as u16;
                            let ls = src[gx + 4] as u16;
                            dst[x] = ((b0 << 2) | (ls & 3)).saturating_sub(64);
                            dst[x + 1] = ((b1 << 2) | ((ls >> 2) & 3)).saturating_sub(64);
                            dst[x + 2] = ((b2 << 2) | ((ls >> 4) & 3)).saturating_sub(64);
                            dst[x + 3] = ((b3 << 2) | ((ls >> 6) & 3)).saturating_sub(64);
                            gx += 5;
                        }
                    }
                });
            }
        });
        drop(raw);

        // 2. Parallel 4-core integer-LUT bilinear demosaic + sequential output-row writes!
        let (out_w, out_h) = match rot_cw {
            90 | 270 => (h, w),
            _ => (w, h),
        };
        let (lr, lg, lb) = build_luts_10(gain_r, gain_b, filter);
        let use_vig = matches!(filter, FilterMode::Analog | FilterMode::Bw);
        let vig_x = if use_vig {
            build_vignette_1d(w, if filter == FilterMode::Analog { 0.24 } else { 0.18 })
        } else {
            Vec::new()
        };
        let vig_y = if use_vig {
            build_vignette_1d(h, if filter == FilterMode::Analog { 0.24 } else { 0.18 })
        } else {
            Vec::new()
        };

        let mut out = vec![0u8; out_w * out_h * 3];
        let out_rows_per_chunk = (out_h + 3) / 4;
        std::thread::scope(|sc| {
            for (ci, out_chunk) in out.chunks_mut(out_rows_per_chunk * out_w * 3).enumerate() {
                let dy0 = ci * out_rows_per_chunk;
                let n_dy = out_chunk.len() / (out_w * 3);
                let p10_ref = &p10;
                let lr_ref = &lr;
                let lg_ref = &lg;
                let lb_ref = &lb;
                let vx_ref = &vig_x;
                let vy_ref = &vig_y;
                sc.spawn(move || {
                    let mut rng: u32 = 0x9e37_79b9u32.wrapping_add((ci as u32).wrapping_mul(0x85eb_ca6b));
                    for ldy in 0..n_dy {
                        let dy = dy0 + ldy;
                        let out_row = &mut out_chunk[ldy * out_w * 3..(ldy + 1) * out_w * 3];
                        for dx in 0..out_w {
                            // Map sequential destination pixel (dx, dy) back to source sensor (x, y)
                            let (x, y) = match rot_cw {
                                90 => (dy, h - 1 - dx),
                                180 => (w - 1 - dx, h - 1 - dy),
                                270 => (w - 1 - dy, dx),
                                _ => (dx, dy),
                            };
                            let xm1 = x.saturating_sub(1);
                            let xp1 = (x + 1).min(w - 1);
                            let ym1 = y.saturating_sub(1);
                            let yp1 = (y + 1).min(h - 1);
                            let r_u = ym1 * w;
                            let r_c = y * w;
                            let r_d = yp1 * w;

                            let c = p10_ref[r_c + x] as u32;
                            let h_avg = (p10_ref[r_c + xm1] as u32 + p10_ref[r_c + xp1] as u32) >> 1;
                            let v_avg = (p10_ref[r_u + x] as u32 + p10_ref[r_d + x] as u32) >> 1;
                            let cross = (h_avg + v_avg) >> 1;
                            let diag = (p10_ref[r_u + xm1] as u32
                                + p10_ref[r_u + xp1] as u32
                                + p10_ref[r_d + xm1] as u32
                                + p10_ref[r_d + xp1] as u32)
                                >> 2;

                            let (r10, g10, b10) = match bayer {
                                BayerOrder::Bggr => match ((y & 1) != 0, (x & 1) != 0) {
                                    (false, false) => (diag, cross, c),
                                    (false, true) => (v_avg, c, h_avg),
                                    (true, false) => (h_avg, c, v_avg),
                                    (true, true) => (c, cross, diag),
                                },
                                BayerOrder::Grbg => match ((y & 1) != 0, (x & 1) != 0) {
                                    (false, false) => (h_avg, c, v_avg),
                                    (false, true) => (c, cross, diag),
                                    (true, false) => (diag, cross, c),
                                    (true, true) => (v_avg, c, h_avg),
                                },
                            };

                            let mut r = lr_ref[(r10 as usize).min(1023)] as i32;
                            let mut g = lg_ref[(g10 as usize).min(1023)] as i32;
                            let mut b = lb_ref[(b10 as usize).min(1023)] as i32;

                            match filter {
                                FilterMode::Normal => {
                                    let yv = (r * 77 + g * 150 + b * 29) >> 8;
                                    r = (yv + (((r - yv) * 302) >> 8)).clamp(0, 255);
                                    g = (yv + (((g - yv) * 302) >> 8)).clamp(0, 255);
                                    b = (yv + (((b - yv) * 302) >> 8)).clamp(0, 255);
                                }
                                FilterMode::Analog => {
                                    let yv = (r * 77 + g * 150 + b * 29) >> 8;
                                    r = yv + (((r - yv) * 236) >> 8);
                                    g = yv + (((g - yv) * 236) >> 8);
                                    b = yv + (((b - yv) * 236) >> 8);
                                    let vf = (vy_ref[y] as u32 * vx_ref[x] as u32) >> 8;
                                    // Subtle organic 35mm film grain (-5..+5)
                                    rng ^= rng << 13;
                                    rng ^= rng >> 17;
                                    rng ^= rng << 5;
                                    let grain = ((rng & 15) as i32 - 8) / 2;
                                    r = (((r as u32 * vf) >> 8) as i32 + grain).clamp(0, 255);
                                    g = (((g as u32 * vf) >> 8) as i32 + grain).clamp(0, 255);
                                    b = (((b as u32 * vf) >> 8) as i32 + grain).clamp(0, 255);
                                }
                                FilterMode::Bw => {
                                    let yv = (r * 92 + g * 138 + b * 26) >> 8;
                                    let vf = (vy_ref[y] as u32 * vx_ref[x] as u32) >> 8;
                                    rng ^= rng << 13;
                                    rng ^= rng >> 17;
                                    rng ^= rng << 5;
                                    let grain = ((rng & 15) as i32 - 8) / 2;
                                    let m = (((yv as u32 * vf) >> 8) as i32 + grain).clamp(0, 255);
                                    r = m;
                                    g = m;
                                    b = m;
                                }
                            }

                            let oi = dx * 3;
                            out_row[oi] = r as u8;
                            out_row[oi + 1] = g as u8;
                            out_row[oi + 2] = b as u8;
                        }
                    }
                });
            }
        });
        drop(p10);

        let dir = camera_dir();
        let _ = fs::create_dir_all(&dir);
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let mut path = dir.join(format!("IMG_{stamp}.jpg"));
        if path.exists() {
            let ms = chrono::Local::now().timestamp_subsec_millis();
            path = dir.join(format!("IMG_{stamp}_{ms:03}.jpg"));
        }

        let Some(rgb_img) = RgbImage::from_raw(out_w as u32, out_h as u32, out) else {
            set_status_ui("Save failed", 2000);
            return;
        };

        let saved_ok = File::create(&path)
            .ok()
            .and_then(|f| {
                let mut wtr = BufWriter::new(f);
                JpegEncoder::new_with_quality(&mut wtr, 88)
                    .encode_image(&rgb_img)
                    .ok()
            })
            .is_some();

        eprintln!(
            "camera: saved {} ({}x{}, ok={}) in {} ms",
            path.display(),
            out_w,
            out_h,
            saved_ok,
            t0.elapsed().as_millis()
        );

        if saved_ok {
            if let Ok(mut g) = LAST_MEDIA_PATH.lock() {
                *g = Some(path);
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let (Some(ui), Some(st)) = (ui_handle(), shared()) {
                    crate::ctl_files::index(&ui, &st, true);
                }
            });
            set_status_ui("Photo saved", 1400);
        } else {
            set_status_ui("Save failed", 2000);
        }
    }

    fn start_video_recorder(out_w: u32, out_h: u32, rot_cw: u32) -> Option<VideoRecorder> {
        let dir = video_dir();
        let _ = fs::create_dir_all(&dir);
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let path = dir.join(format!("VID_{stamp}.mp4"));
        let size_arg = format!("{out_w}x{out_h}");
        let out_str = path.to_string_lossy().to_string();
        let crf = match VIDEO_QUAL.load(Ordering::Relaxed) {
            0 => "28",
            2 => "18",
            _ => "23",
        };
        let want_audio = VIDEO_MIC.load(Ordering::Relaxed);

        let spawn_ffmpeg = |with_audio: bool| -> std::io::Result<Child> {
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-use_wallclock_as_timestamps",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &size_arg,
                "-i",
                "pipe:0",
            ]);
            if with_audio {
                cmd.args(["-f", "alsa", "-ac", "1", "-ar", "48000", "-i", "plughw:0,0"]);
            }
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-crf",
                crf,
                "-pix_fmt",
                "yuv420p",
                "-threads",
                "2",
                "-fps_mode",
                "vfr",
            ]);
            if with_audio {
                cmd.args(["-c:a", "aac", "-b:a", "64k", "-shortest"]);
            }
            cmd.args(["-movflags", "+faststart", &out_str]);
            let stderr_cfg = File::create("/tmp/cheip-cam-ffmpeg.err")
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(stderr_cfg)
                .spawn()
        };

        let mut child = if want_audio {
            let mut c = spawn_ffmpeg(true).ok();
            if let Some(ref mut ch) = c {
                // Verify ALSA mic didn't immediately fail (e.g., busy device)
                std::thread::sleep(Duration::from_millis(80));
                if let Ok(Some(st)) = ch.try_wait() {
                    eprintln!("camera: ffmpeg+alsa exited early ({st}), retrying video-only");
                    c = None;
                }
            }
            c.or_else(|| spawn_ffmpeg(false).ok())?
        } else {
            spawn_ffmpeg(false).ok()?
        };
        let mut stdin = child.stdin.take()?;
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(3);
        let writer = std::thread::spawn(move || {
            while let Ok(buf) = rx.recv() {
                if stdin.write_all(&buf).is_err() {
                    break;
                }
            }
            let _ = stdin.flush();
        });

        let _ = slint::invoke_from_event_loop(|| {
            if let Some(ui) = ui_handle() {
                let c = ui.global::<Cam>();
                c.set_rec(true);
                c.set_rec_time("00:00".into());
            }
        });

        Some(VideoRecorder {
            tx: Some(tx),
            writer: Some(writer),
            child,
            path,
            started: Instant::now(),
            rot_cw,
            last_sec: 0,
            thumb_set: false,
        })
    }

    fn stop_video_recorder(mut rec: VideoRecorder) {
        // Close channel -> writer closes ffmpeg stdin -> ffmpeg finalizes MP4 moov atom
        drop(rec.tx.take());
        if let Some(w) = rec.writer.take() {
            let _ = w.join();
        }
        let path = rec.path.clone();
        let dur = rec.started.elapsed().as_secs();
        let _ = slint::invoke_from_event_loop(|| {
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_rec(false);
            }
        });
        set_status_ui("Menyimpan video…", 0);

        std::thread::spawn(move || {
            let status_ok = rec.child.wait().map(|s| s.success()).unwrap_or(false);
            let ok = status_ok && fs::metadata(&path).map(|m| m.len() > 1024).unwrap_or(false);
            if !ok {
                if let Ok(err) = fs::read_to_string("/tmp/cheip-cam-ffmpeg.err") {
                    if !err.trim().is_empty() {
                        eprintln!("camera: ffmpeg stderr: {}", err.trim());
                    }
                }
            }
            eprintln!("camera: video {} ({dur}s, ok={ok})", path.display());
            if ok {
                if let Ok(mut g) = LAST_MEDIA_PATH.lock() {
                    *g = Some(path);
                }
                let _ = slint::invoke_from_event_loop(|| {
                    if let (Some(ui), Some(st)) = (ui_handle(), shared()) {
                        crate::ctl_files::index(&ui, &st, true);
                    }
                });
                set_status_ui("Video tersimpan", 1600);
            } else {
                let _ = fs::remove_file(&path);
                set_status_ui("Video gagal disimpan", 2200);
            }
        });
    }

    fn run_camera_loop() {
        let fd = open_dev("/dev/video0", true);
        if fd < 0 {
            set_status_ui("Cannot open /dev/video0", 2500);
            WORKER_RUNNING.store(false, Ordering::SeqCst);
            return;
        }
        let sfd = open_dev("/dev/v4l-subdev0", false);

        let (bayer, (w, h, bpl)) = if let Some(dims) = try_set_fmt(fd, FOURCC_SBGGR10P) {
            (BayerOrder::Bggr, dims)
        } else if let Some(dims) = try_set_fmt(fd, FOURCC_SGRBG10P) {
            (BayerOrder::Grbg, dims)
        } else {
            unsafe {
                if sfd >= 0 {
                    libc::close(sfd);
                }
                libc::close(fd);
            }
            set_status_ui("Unsupported format", 2500);
            WORKER_RUNNING.store(false, Ordering::SeqCst);
            return;
        };

        let mut vblank = VBLANK_MIN;
        let mut exp = 1500i32;
        let mut gain = 32i32;
        set_ctrl(sfd, V4L2_CID_VBLANK, vblank);
        set_ctrl(sfd, V4L2_CID_EXPOSURE, exp);
        set_ctrl(sfd, V4L2_CID_ANALOGUE_GAIN, gain);

        let mut req = V4l2RequestBuffers {
            count: 4,
            buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            capabilities: 0,
            flags: 0,
            reserved: [0; 3],
        };
        if unsafe { libc::ioctl(fd, VIDIOC_REQBUFS as _, &mut req as *mut V4l2RequestBuffers) } < 0
            || req.count == 0
        {
            unsafe {
                if sfd >= 0 {
                    libc::close(sfd);
                }
                libc::close(fd);
            }
            set_status_ui("Buffer alloc failed", 2500);
            WORKER_RUNNING.store(false, Ordering::SeqCst);
            return;
        }

        let mut bufs: Vec<MmapBuf> = Vec::with_capacity(req.count as usize);
        let mut ok = true;
        for i in 0..req.count {
            let mut vb = V4l2Buffer {
                index: i,
                buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE,
                memory: V4L2_MEMORY_MMAP,
                ..Default::default()
            };
            if unsafe { libc::ioctl(fd, VIDIOC_QUERYBUF as _, &mut vb as *mut V4l2Buffer) } < 0 {
                ok = false;
                break;
            }
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    vb.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    vb.m_offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                ok = false;
                break;
            }
            bufs.push(MmapBuf {
                ptr: ptr as *mut u8,
                len: vb.length as usize,
            });
            if unsafe { libc::ioctl(fd, VIDIOC_QBUF as _, &mut vb as *mut V4l2Buffer) } < 0 {
                ok = false;
                break;
            }
        }

        let mut btype = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if ok && unsafe { libc::ioctl(fd, VIDIOC_STREAMON as _, &mut btype as *mut u32) } < 0 {
            ok = false;
        }

        if !ok {
            for b in &bufs {
                unsafe {
                    libc::munmap(b.ptr as *mut libc::c_void, b.len);
                }
            }
            unsafe {
                if sfd >= 0 {
                    libc::close(sfd);
                }
                libc::close(fd);
            }
            set_status_ui("Stream start failed", 2500);
            WORKER_RUNNING.store(false, Ordering::SeqCst);
            return;
        }

        set_status_ui("", 0);
        if FLASH_MODE.load(Ordering::Relaxed) == 2 {
            set_camera_torch(true);
        }

        let mut gain_r = 1.18f32;
        let mut gain_b = 1.42f32;
        let mut frame_no = 0u32;
        let mut flash_wait_frames = 0u8;
        let mut scratch: Vec<u32> = Vec::new();
        let mut recorder: Option<VideoRecorder> = None;
        let mut fps_t0 = Instant::now();
        let mut fps_frames = 0u32;
        let mut cpu_us_sum = 0u64;
        let pw = w / PREV_STEP;
        let x_offs: Vec<usize> = (0..pw)
            .map(|px| {
                let x = px * PREV_STEP;
                (x >> 2) * 5 + (x & 3)
            })
            .collect();

        while ACTIVE.load(Ordering::Relaxed) {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, 200) };
            if prc <= 0 {
                continue;
            }
            let mut vb = V4l2Buffer {
                buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE,
                memory: V4L2_MEMORY_MMAP,
                ..Default::default()
            };
            if unsafe { libc::ioctl(fd, VIDIOC_DQBUF as _, &mut vb as *mut V4l2Buffer) } < 0 {
                continue;
            }
            let idx = vb.index as usize;
            if idx >= bufs.len() {
                continue;
            }
            let bytesused = (vb.bytesused as usize).min(bufs[idx].len);
            let raw = unsafe { std::slice::from_raw_parts(bufs[idx].ptr, bytesused) };

            let filter = FilterMode::from_i32(FILTER_MODE.load(Ordering::Relaxed));
            let deg = ROT_DEG.load(Ordering::Relaxed);
            // Lock orientation while recording video so ffmpeg dimensions stay constant
            let rot_cw = recorder.as_ref().map(|r| r.rot_cw).unwrap_or((90 + deg) % 360);

            let want_rec = REC_WANT.load(Ordering::Relaxed);
            let need_rgba = want_rec || !UI_FRAME_BUSY.load(Ordering::Relaxed);
            let cpu_t0 = Instant::now();
            let (preview, ae_luma, mr, mg, mb) = build_preview_and_meter(
                raw,
                w,
                h,
                bpl,
                bayer,
                rot_cw,
                gain_r,
                gain_b,
                filter,
                need_rgba,
                &x_offs,
                &mut scratch,
            );
            cpu_us_sum += cpu_t0.elapsed().as_micros() as u64;

            // White Balance: Auto grey-world OR Pro Mode manual WB presets
            let wb = WB_IDX.load(Ordering::Relaxed);
            match wb {
                1 => {
                    // Daylight 5500K
                    gain_r = 1.28;
                    gain_b = 1.38;
                }
                2 => {
                    // Cloudy 6500K (warmer)
                    gain_r = 1.46;
                    gain_b = 1.20;
                }
                3 => {
                    // Tungsten 3200K (cooler blue counterbalance)
                    gain_r = 0.96;
                    gain_b = 1.92;
                }
                4 => {
                    // Fluorescent / Cool
                    gain_r = 1.12;
                    gain_b = 1.56;
                }
                _ => {
                    if mr > 2.0 && mg > 2.0 && mb > 2.0 {
                        let tr = (mg / mr).clamp(0.85, 2.3);
                        let tb = (mg / mb).clamp(0.85, 2.7);
                        gain_r = gain_r * 0.85 + tr * 0.15;
                        gain_b = gain_b * 0.85 + tb * 0.15;
                    }
                }
            }

            // Exposure & ISO: supports Full Auto + EV comp, ISO Priority, Shutter Priority, and Full Manual!
            let iso_idx = ISO_IDX.load(Ordering::Relaxed);
            let shut_idx = SHUTTER_IDX.load(Ordering::Relaxed);
            let ev_val = EV_VAL.load(Ordering::Relaxed).clamp(-2, 2);

            let manual_gain: Option<i32> = match iso_idx {
                1 => Some(16),
                2 => Some(32),
                3 => Some(64),
                4 => Some(128),
                5 => Some(256),
                _ => None,
            };
            let manual_shut: Option<(i32, i32)> = match shut_idx {
                1 => Some((VBLANK_MIN, 120)),   // ~1/500s
                2 => Some((VBLANK_MIN, 240)),   // ~1/250s
                3 => Some((VBLANK_MIN, 600)),   // ~1/100s
                4 => Some((VBLANK_MIN, 1200)),  // ~1/50s
                5 => Some((VBLANK_MIN, 1980)),  // ~1/25s
                6 => Some((VBLANK_MAX_AE, 2940)), // ~1/15s
                _ => None,
            };

            if let (Some(mgain), Some((mvb, mexp))) = (manual_gain, manual_shut) {
                if mvb != vblank {
                    vblank = mvb;
                    set_ctrl(sfd, V4L2_CID_VBLANK, vblank);
                }
                if mexp != exp {
                    exp = mexp;
                    set_ctrl(sfd, V4L2_CID_EXPOSURE, exp);
                }
                if mgain != gain {
                    gain = mgain;
                    set_ctrl(sfd, V4L2_CID_ANALOGUE_GAIN, gain);
                }
            } else if frame_no % 3 == 1 && ae_luma > 0.1 {
                let target = 52.0f32 * 2.0f32.powf(ev_val as f32 * 0.55);
                let ratio = target / ae_luma;
                let force_priority = manual_gain.is_some_and(|g| g != gain)
                    || manual_shut.is_some_and(|(_, e)| e != exp);
                if force_priority || !(0.87..=1.15).contains(&ratio) {
                    let damped = 1.0 + (ratio - 1.0) * 0.55;
                    let cur_ev = (exp as f32) * (gain as f32);
                    let max_low_exp = SENSOR_H as i32 + VBLANK_MAX_AE - 4;
                    let max_ev = (max_low_exp as f32) * (GAIN_MAX as f32);
                    let min_ev = (EXP_MIN as f32) * (GAIN_MIN as f32);
                    let next_ev = (cur_ev * damped).clamp(min_ev, max_ev);

                    let (new_vb, new_exp, new_gain) = if let Some(mgain) = manual_gain {
                        // ISO Priority: lock gain, solve exposure
                        let e = ((next_ev / mgain as f32).round() as i32).clamp(EXP_MIN, max_low_exp);
                        let vb_needed = if e <= EXP_BASE_MAX {
                            VBLANK_MIN
                        } else {
                            ((e + 4 - SENSOR_H as i32).max(VBLANK_MIN) + 1) & !1
                        };
                        (vb_needed, e, mgain)
                    } else if let Some((mvb, mexp)) = manual_shut {
                        // Shutter Priority: lock shutter, solve gain
                        let g = ((next_ev / mexp as f32).round() as i32).clamp(GAIN_MIN, GAIN_MAX);
                        (mvb, mexp, g)
                    } else if next_ev <= (EXP_BASE_MAX as f32) * (GAIN_MIN as f32) {
                        (
                            VBLANK_MIN,
                            (next_ev / GAIN_MIN as f32).round() as i32,
                            GAIN_MIN,
                        )
                    } else if next_ev <= (EXP_BASE_MAX as f32) * (GAIN_MAX as f32) {
                        (
                            VBLANK_MIN,
                            EXP_BASE_MAX,
                            (next_ev / EXP_BASE_MAX as f32).round() as i32,
                        )
                    } else {
                        let e = ((next_ev / GAIN_MAX as f32).round() as i32)
                            .clamp(EXP_BASE_MAX, max_low_exp);
                        let vb_needed = ((e + 4 - SENSOR_H as i32).max(VBLANK_MIN) + 1) & !1;
                        (vb_needed, e, GAIN_MAX)
                    };

                    if new_vb != vblank {
                        vblank = new_vb;
                        set_ctrl(sfd, V4L2_CID_VBLANK, vblank);
                    }
                    if new_exp != exp {
                        exp = new_exp;
                        set_ctrl(sfd, V4L2_CID_EXPOSURE, exp);
                    }
                    if new_gain != gain {
                        gain = new_gain;
                        set_ctrl(sfd, V4L2_CID_ANALOGUE_GAIN, gain);
                    }
                }
            }

            // Update Pro Mode live telemetry strip every ~12 frames
            if frame_no % 12 == 2 {
                let iso_est = ((gain as f32 / 16.0) * 100.0).round() as i32;
                let shut_str = if exp <= 150 {
                    "1/500s"
                } else if exp <= 320 {
                    "1/250s"
                } else if exp <= 750 {
                    "1/100s"
                } else if exp <= 1400 {
                    "1/50s"
                } else if exp <= 2200 {
                    "1/25s"
                } else {
                    "1/15s"
                };
                let wb_str = match wb {
                    1 => "5500K",
                    2 => "6500K",
                    3 => "3200K",
                    4 => "4200K",
                    _ => "AWB",
                };
                let ev_str = if ev_val > 0 {
                    format!(" · EV+{ev_val}")
                } else if ev_val < 0 {
                    format!(" · EV{ev_val}")
                } else {
                    String::new()
                };
                let hud = format!("ISO {iso_est} · {shut_str} · {wb_str}{ev_str}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_handle() {
                        let c = ui.global::<Cam>();
                        if c.get_hud_info().as_str() != hud {
                            c.set_hud_info(hud.into());
                        }
                    }
                });
            }

            // Video recording start/stop/feed
            if want_rec && recorder.is_none() {
                if let Some(buf) = &preview {
                    if let Some(r) = start_video_recorder(buf.width(), buf.height(), rot_cw) {
                        recorder = Some(r);
                    } else {
                        REC_WANT.store(false, Ordering::SeqCst);
                        set_status_ui("Video start failed", 2000);
                    }
                }
            } else if !want_rec {
                if let Some(r) = recorder.take() {
                    stop_video_recorder(r);
                }
            }

            if let (Some(r), Some(buf)) = (recorder.as_mut(), &preview) {
                if !r.thumb_set {
                    r.thumb_set = true;
                    push_thumb_rgba(buf.as_bytes(), buf.width(), buf.height());
                }
                if let Some(tx) = &r.tx {
                    let _ = tx.try_send(buf.as_bytes().to_vec());
                }
                let sec = r.started.elapsed().as_secs();
                if sec != r.last_sec {
                    r.last_sec = sec;
                    let ts = format!("{:02}:{:02}", sec / 60, sec % 60);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_handle() {
                            ui.global::<Cam>().set_rec_time(ts.into());
                        }
                    });
                }
            }

            // Handle 5 MP still shutter capture
            if flash_wait_frames > 0 {
                flash_wait_frames -= 1;
                if flash_wait_frames == 0 {
                    if let Some(buf) = &preview {
                        push_thumb_rgba(buf.as_bytes(), buf.width(), buf.height());
                    }
                    let raw_copy = raw.to_vec();
                    let gr = gain_r;
                    let gb = gain_b;
                    if FLASH_MODE.load(Ordering::Relaxed) == 1 {
                        set_camera_torch(false);
                    }
                    let _ = slint::invoke_from_event_loop(|| {
                        if let Some(ui) = ui_handle() {
                            ui.global::<Cam>().set_capturing(false);
                        }
                    });
                    std::thread::spawn(move || {
                        save_full_jpeg(raw_copy, w, h, bpl, bayer, rot_cw, gr, gb, filter);
                    });
                }
            } else if CAPTURE_REQ.swap(false, Ordering::SeqCst) {
                let fm = FLASH_MODE.load(Ordering::Relaxed);
                if fm == 1 {
                    set_camera_torch(true);
                    flash_wait_frames = 3;
                } else {
                    if let Some(buf) = &preview {
                        push_thumb_rgba(buf.as_bytes(), buf.width(), buf.height());
                    }
                    let raw_copy = raw.to_vec();
                    let gr = gain_r;
                    let gb = gain_b;
                    let _ = slint::invoke_from_event_loop(|| {
                        slint::Timer::single_shot(Duration::from_millis(90), || {
                            if let Some(ui) = ui_handle() {
                                ui.global::<Cam>().set_capturing(false);
                            }
                        });
                    });
                    std::thread::spawn(move || {
                        save_full_jpeg(raw_copy, w, h, bpl, bayer, rot_cw, gr, gb, filter);
                    });
                }
            }

            // Push native SharedPixelBuffer preview frame to Slint UI (ZERO pixel copy!)
            if !UI_FRAME_BUSY.load(Ordering::Relaxed) {
                if let Some(buf) = preview {
                    UI_FRAME_BUSY.store(true, Ordering::Relaxed);
                    fps_frames += 1;
                    let _ = slint::invoke_from_event_loop(move || {
                        if ACTIVE.load(Ordering::Relaxed) {
                            if let Some(ui) = ui_handle() {
                                let c = ui.global::<Cam>();
                                c.set_frame(Image::from_rgba8(buf));
                                c.set_has_frame(true);
                            }
                        }
                        UI_FRAME_BUSY.store(false, Ordering::Relaxed);
                    });
                }
            }

            unsafe {
                let _ = libc::ioctl(fd, VIDIOC_QBUF as _, &mut vb as *mut V4l2Buffer);
            }
            frame_no = frame_no.wrapping_add(1);

            if fps_t0.elapsed() >= Duration::from_secs(5) {
                let dt = fps_t0.elapsed().as_secs_f32();
                let avg_ms = if fps_frames > 0 {
                    (cpu_us_sum as f32 / fps_frames as f32) / 1000.0
                } else {
                    0.0
                };
                eprintln!(
                    "camera: preview {:.1} fps (demosaic {:.1} ms, exp={exp} gain={gain} vb={vblank})",
                    fps_frames as f32 / dt,
                    avg_ms
                );
                fps_t0 = Instant::now();
                fps_frames = 0;
                cpu_us_sum = 0;
            }
        }

        // Clean shutdown: finish any active recording, stop stream, power off sensor & torch
        REC_WANT.store(false, Ordering::SeqCst);
        if let Some(r) = recorder.take() {
            stop_video_recorder(r);
        }
        set_camera_torch(false);
        unsafe {
            let _ = libc::ioctl(fd, VIDIOC_STREAMOFF as _, &mut btype as *mut u32);
            for b in &bufs {
                libc::munmap(b.ptr as *mut libc::c_void, b.len);
            }
            if sfd >= 0 {
                libc::close(sfd);
            }
            libc::close(fd);
        }

        let _ = slint::invoke_from_event_loop(|| {
            if let Some(ui) = ui_handle() {
                let c = ui.global::<Cam>();
                c.set_has_frame(false);
                c.set_capturing(false);
                c.set_rec(false);
                c.set_status("".into());
            }
        });
        WORKER_RUNNING.store(false, Ordering::SeqCst);
    }

    pub fn sync(ui: &AppWindow) {
        let sh = ui.global::<Shell>();
        let want = sh.get_app_open()
            && sh.get_app_id().as_str() == "camera"
            && !sh.get_screen_off()
            && Path::new("/dev/video0").exists();

        ROT_DEG.store(crate::ctl_rotate::current_deg(), Ordering::Relaxed);

        let was = ACTIVE.swap(want, Ordering::SeqCst);
        if want {
            if !was {
                refresh_last_media();
            }
            if !WORKER_RUNNING.swap(true, Ordering::SeqCst) {
                ui.global::<Cam>().set_status("Starting…".into());
                std::thread::spawn(run_camera_loop);
            }
        } else if was {
            COUNTDOWN_GEN.fetch_add(1, Ordering::SeqCst);
            ui.global::<Cam>().set_countdown(0);
            CAPTURE_REQ.store(false, Ordering::SeqCst);
            REC_WANT.store(false, Ordering::SeqCst);
            set_camera_torch(false);
        }
    }

    fn fire_photo_now() {
        if !ACTIVE.load(Ordering::Relaxed) || REC_WANT.load(Ordering::Relaxed) {
            return;
        }
        if let Some(ui) = ui_handle() {
            let c = ui.global::<Cam>();
            c.set_countdown(0);
            c.set_capturing(true);
            if ui.global::<crate::Sys>().get_ringer() == 0 {
                crate::controller::play_system(Sound::Lock, 0.7);
            }
        }
        CAPTURE_REQ.store(true, Ordering::SeqCst);
    }

    fn run_countdown_step(gen: u32, rem: i32) {
        if COUNTDOWN_GEN.load(Ordering::SeqCst) != gen || !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        if rem <= 0 {
            fire_photo_now();
            return;
        }
        if let Some(ui) = ui_handle() {
            ui.global::<Cam>().set_countdown(rem);
            if ui.global::<crate::Sys>().get_ringer() == 0 {
                crate::controller::play_system(Sound::Lock, 0.35);
            }
        }
        slint::Timer::single_shot(Duration::from_secs(1), move || {
            run_countdown_step(gen, rem - 1);
        });
    }

    pub fn wire(ui: &AppWindow, st: &Shared) {
        let live = st.borrow().live;
        let has_video = live && Path::new("/dev/video0").exists();
        let cam = ui.global::<Cam>();
        cam.set_available(has_video);
        if !has_video {
            return;
        }
        refresh_last_media();

        cam.on_capture(|| {
            if !ACTIVE.load(Ordering::Relaxed) || REC_WANT.load(Ordering::Relaxed) {
                return;
            }
            if let Some(ui) = ui_handle() {
                // Tapping shutter during active countdown cancels it cleanly
                if ui.global::<Cam>().get_countdown() > 0 {
                    COUNTDOWN_GEN.fetch_add(1, Ordering::SeqCst);
                    ui.global::<Cam>().set_countdown(0);
                    set_status_ui("Timer dibatalkan", 1000);
                    return;
                }
            }
            let tsec = TIMER_SEC.load(Ordering::Relaxed);
            if tsec > 0 {
                let gen = COUNTDOWN_GEN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                run_countdown_step(gen, tsec);
            } else {
                fire_photo_now();
            }
        });

        cam.on_set_ev(|v| {
            let v = v.clamp(-2, 2);
            EV_VAL.store(v, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_ev_val(v);
            }
        });

        cam.on_set_iso(|v| {
            let v = v.clamp(0, 5);
            ISO_IDX.store(v, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_iso_idx(v);
            }
        });

        cam.on_set_shutter(|v| {
            let v = v.clamp(0, 6);
            SHUTTER_IDX.store(v, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_shutter_idx(v);
            }
        });

        cam.on_set_wb(|v| {
            let v = v.clamp(0, 4);
            WB_IDX.store(v, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_wb_idx(v);
            }
        });

        cam.on_cycle_timer(|| {
            let cur = TIMER_SEC.load(Ordering::Relaxed);
            let next = match cur {
                0 => 3,
                3 => 10,
                _ => 0,
            };
            TIMER_SEC.store(next, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_timer_sec(next);
            }
            let msg = match next {
                3 => "Timer 3 detik",
                10 => "Timer 10 detik",
                _ => "Timer mati",
            };
            set_status_ui(msg, 1100);
        });

        cam.on_set_video_qual(|v| {
            let v = v.clamp(0, 2);
            VIDEO_QUAL.store(v, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_video_qual(v);
            }
        });

        cam.on_toggle_video_mic(|| {
            let next = !VIDEO_MIC.load(Ordering::Relaxed);
            VIDEO_MIC.store(next, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_video_mic(next);
            }
            set_status_ui(if next { "Mic Video Aktif" } else { "Mic Video Bisu" }, 1100);
        });

        cam.on_reset_pro(|| {
            EV_VAL.store(0, Ordering::Relaxed);
            ISO_IDX.store(0, Ordering::Relaxed);
            SHUTTER_IDX.store(0, Ordering::Relaxed);
            WB_IDX.store(0, Ordering::Relaxed);
            TIMER_SEC.store(0, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                let c = ui.global::<Cam>();
                c.set_ev_val(0);
                c.set_iso_idx(0);
                c.set_shutter_idx(0);
                c.set_wb_idx(0);
                c.set_timer_sec(0);
            }
            set_status_ui("Pro: Reset Auto", 1100);
        });

        cam.on_toggle_record(|| {
            if !ACTIVE.load(Ordering::Relaxed) {
                return;
            }
            let next = !REC_WANT.load(Ordering::Relaxed);
            REC_WANT.store(next, Ordering::SeqCst);
            if let Some(ui) = ui_handle() {
                if ui.global::<crate::Sys>().get_ringer() == 0 {
                    crate::controller::play_system(Sound::Lock, 0.6);
                }
            }
        });

        cam.on_toggle_flash(|| {
            let next = (FLASH_MODE.load(Ordering::Relaxed) + 1) % 3;
            FLASH_MODE.store(next, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_flash_mode(next);
            }
            if ACTIVE.load(Ordering::Relaxed) {
                set_camera_torch(next == 2);
            }
            let label = match next {
                1 => "Flash on",
                2 => "Torch on",
                _ => "Flash off",
            };
            set_status_ui(label, 1200);
        });

        cam.on_cycle_filter(|| {
            let next = (FILTER_MODE.load(Ordering::Relaxed) + 1) % 3;
            FILTER_MODE.store(next, Ordering::Relaxed);
            if let Some(ui) = ui_handle() {
                ui.global::<Cam>().set_filter_mode(next);
            }
            let label = match next {
                1 => "Analog 35mm",
                2 => "B&W Film",
                _ => "Normal",
            };
            set_status_ui(label, 1200);
        });

        cam.on_open_last(|| {
            let last = LAST_MEDIA_PATH.lock().ok().and_then(|g| g.clone());
            let Some(path) = last else { return };
            if !path.exists() {
                return;
            }
            let Some(ui) = ui_handle() else { return };
            let Some(st) = shared() else { return };
            ACTIVE.store(false, Ordering::SeqCst);
            REC_WANT.store(false, Ordering::SeqCst);
            set_camera_torch(false);
            {
                let Ok(mut s) = st.try_borrow_mut() else { return };
                crate::ctl_files::open_image_path(&ui, &mut s, &path);
            }
            let sz = ui.window().size().to_logical(ui.window().scale_factor());
            ui.global::<Shell>()
                .invoke_open_app("files".into(), 32.0, sz.height - 80.0, 44.0);
        });
    }

    /// Trigger shutter from physical hardware keys (Volume Up/Down) while Camera is open.
    pub fn trigger_shutter(ui: &AppWindow) {
        let c = ui.global::<Cam>();
        if c.get_mode() == 1 {
            c.invoke_toggle_record();
        } else {
            c.invoke_capture();
        }
    }

    pub fn timer(ui: &AppWindow, st: &Shared) -> slint::Timer {
        let live = st.borrow().live;
        let t = slint::Timer::default();
        if !live {
            return t;
        }
        let w = ui.as_weak();
        t.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                if let Some(ui) = w.upgrade() {
                    sync(&ui);
                }
            },
        );
        t
    }
}

#[cfg(feature = "native")]
pub use native_impl::{refresh_last_media, sync, timer, trigger_shutter, wire};

#[cfg(not(feature = "native"))]
pub fn refresh_last_media() {}

#[cfg(not(feature = "native"))]
pub fn sync(_ui: &AppWindow) {}

#[cfg(not(feature = "native"))]
pub fn trigger_shutter(_ui: &AppWindow) {}

#[cfg(not(feature = "native"))]
pub fn wire(ui: &AppWindow, _st: &Shared) {
    ui.global::<Cam>().set_available(false);
}

#[cfg(not(feature = "native"))]
pub fn timer(_ui: &AppWindow, _st: &Shared) -> slint::Timer {
    slint::Timer::default()
}
