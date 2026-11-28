// Animated Telegram stickers (.tgs = gzipped Lottie JSON), rendered like Telegram does:
// every frame once with the system's librlottie (the library Telegram itself uses, loaded at
// runtime so no -dev package is needed), at the size it's shown, kept in memory.
use std::{ffi::{CString, c_char, c_void}, io::{Read, Write}, path::Path, process::{Command, Stdio}};

type FromData = unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_void;
type TotalFrame = unsafe extern "C" fn(*const c_void) -> usize;
type FrameRate = unsafe extern "C" fn(*const c_void) -> f64;
type Render = unsafe extern "C" fn(*mut c_void, usize, *mut u32, usize, usize, usize);
type Destroy = unsafe extern "C" fn(*mut c_void);

/// pixel size the stickers are rendered at (they're drawn ~160 px in the chat)
const SIZE: usize = 256;

fn library() -> Result<libloading::Library, String> {
    for name in ["librlottie.so.0", "librlottie.so.0-1", "/usr/lib/x86_64-linux-gnu/librlottie.so.0-1", "librlottie.so"] {
        if let Ok(l) = unsafe { libloading::Library::new(name) } { return Ok(l); }
    }
    Err("librlottie not found".into())
}

fn ffmpeg() -> String {
    let local = format!("{}/.local/bin/ffmpeg", std::env::var("HOME").unwrap_or_default());
    if Path::new(&local).exists() { local } else { "ffmpeg".into() }
}

/// all frames at w×h on a black background, at most `max_fps` (frames are skipped evenly)
pub fn render_frames(tgs: &[u8], w: u32, h: u32, max_fps: f64) -> Result<(Vec<image::DynamicImage>, f64), String> {
    let mut json = Vec::new();
    flate2::read::GzDecoder::new(tgs).read_to_end(&mut json).map_err(|e| format!("not a tgs: {e}"))?;
    let json = CString::new(json).map_err(|_| "bad sticker data")?;
    let empty = CString::new("").unwrap();
    let lib = library()?;
    let (w, h) = (w.max(1) as usize, h.max(1) as usize);
    unsafe {
        let from_data: libloading::Symbol<FromData> = lib.get(b"lottie_animation_from_data").map_err(|e| e.to_string())?;
        let total: libloading::Symbol<TotalFrame> = lib.get(b"lottie_animation_get_totalframe").map_err(|e| e.to_string())?;
        let rate: libloading::Symbol<FrameRate> = lib.get(b"lottie_animation_get_framerate").map_err(|e| e.to_string())?;
        let render: libloading::Symbol<Render> = lib.get(b"lottie_animation_render").map_err(|e| e.to_string())?;
        let destroy: libloading::Symbol<Destroy> = lib.get(b"lottie_animation_destroy").map_err(|e| e.to_string())?;
        let anim = from_data(json.as_ptr(), empty.as_ptr(), empty.as_ptr());
        if anim.is_null() { return Err("rlottie couldn't read the sticker".into()); }
        let frames = total(anim).clamp(1, 600);
        let fps = rate(anim);
        let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
        let step = (fps / max_fps).ceil().max(1.0) as usize;
        let mut buf = vec![0u32; w * h];
        let mut out = vec![];
        for f in (0..frames).step_by(step) {
            render(anim, f, buf.as_mut_ptr(), w, h, w * 4);
            // premultiplied BGRA on black = just the color channels
            let mut rgb = image::RgbImage::new(w as u32, h as u32);
            for (i, px) in buf.iter().enumerate() {
                let (b, g, r) = (*px & 0xff, (*px >> 8) & 0xff, (*px >> 16) & 0xff);
                rgb.put_pixel((i % w) as u32, (i / w) as u32, image::Rgb([r as u8, g as u8, b as u8]));
            }
            out.push(image::DynamicImage::ImageRgb8(rgb));
        }
        destroy(anim);
        Ok((out, fps / step as f64))
    }
}

#[allow(dead_code)]
pub fn to_video(tgs: &[u8], out: &Path) -> Result<(), String> {
    let mut json = Vec::new();
    flate2::read::GzDecoder::new(tgs).read_to_end(&mut json).map_err(|e| format!("not a tgs: {e}"))?;
    let json = CString::new(json).map_err(|_| "bad sticker data")?;
    let empty = CString::new("").unwrap();
    let lib = library()?;
    unsafe {
        let from_data: libloading::Symbol<FromData> = lib.get(b"lottie_animation_from_data").map_err(|e| e.to_string())?;
        let total: libloading::Symbol<TotalFrame> = lib.get(b"lottie_animation_get_totalframe").map_err(|e| e.to_string())?;
        let rate: libloading::Symbol<FrameRate> = lib.get(b"lottie_animation_get_framerate").map_err(|e| e.to_string())?;
        let render: libloading::Symbol<Render> = lib.get(b"lottie_animation_render").map_err(|e| e.to_string())?;
        let destroy: libloading::Symbol<Destroy> = lib.get(b"lottie_animation_destroy").map_err(|e| e.to_string())?;
        // the key is rlottie's cache key: an empty one means "don't cache"
        let anim = from_data(json.as_ptr(), empty.as_ptr(), empty.as_ptr());
        if anim.is_null() { return Err("rlottie couldn't read the sticker".into()); }
        let frames = total(anim).clamp(1, 600);
        let fps = rate(anim);
        let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
        let mut child = Command::new(ffmpeg())
            .args(["-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{SIZE}x{SIZE}"), "-r", &format!("{fps}"), "-i", "-"])
            .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p", "-f", "mp4"]).arg(out)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|e| format!("ffmpeg: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("ffmpeg stdin")?;
        let mut buf = vec![0u32; SIZE * SIZE];
        let mut ok = true;
        for f in 0..frames {
            // premultiplied BGRA: transparent parts come out black, the app's background
            render(anim, f, buf.as_mut_ptr(), SIZE, SIZE, SIZE * 4);
            let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 4);
            if stdin.write_all(bytes).is_err() { ok = false; break; }
        }
        destroy(anim);
        drop(stdin);
        let status = child.wait().map_err(|e| e.to_string())?;
        if !ok || !status.success() { return Err("ffmpeg couldn't encode the sticker".into()); }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn renders_a_tgs() {
        // a 30-frame Lottie animation: a red square sliding across
        let json = r#"{"v":"5.5.2","fr":30,"ip":0,"op":30,"w":512,"h":512,"nm":"t","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"s","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":1,"k":[{"t":0,"s":[100,256,0],"i":{"x":[0.5],"y":[0.5]},"o":{"x":[0.5],"y":[0.5]}},{"t":29,"s":[412,256,0]}]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,"shapes":[{"ty":"rc","d":1,"s":{"a":0,"k":[100,100]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":0},"nm":"r"},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100},"nm":"f"}],"ip":0,"op":30,"st":0,"bm":0}]}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, json.as_bytes()).unwrap();
        let tgs = gz.finish().unwrap();
        let out = std::env::temp_dir().join("telegram-tui-test-sticker.mp4");
        let _ = std::fs::remove_file(&out);
        super::to_video(&tgs, &out).expect("converted");
        let (frames, fps) = super::render_frames(&tgs, 64, 64, 30.0).expect("frames");
        assert_eq!((frames.len(), fps), (30, 30.0));
        // frame 15: the red square is in the middle
        let px = frames[15].to_rgb8().get_pixel(32, 32).0;
        assert!(px[0] > 200 && px[1] < 50, "middle pixel {px:?}");
        let size = std::fs::metadata(&out).unwrap().len();
        println!("sticker video: {} bytes at {}", size, out.display());
        assert!(size > 1000);
    }
}
