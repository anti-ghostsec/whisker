//! AVIF pictures (AV1 in a HEIF box), which the `image` crate can't read
//! without a C library. The box is opened with `avif-parse` (Mozilla's, as
//! Firefox uses) and the AV1 picture decoded with rav1d, the Rust port of
//! dav1d, then turned from YUV into RGBA here. Only stills: an animated
//! AVIF shows its first picture.

use anyhow::{Result, anyhow, bail};
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{DAV1D_MC_BT709, DAV1D_MC_BT2020_CL, DAV1D_MC_BT2020_NCL, DAV1D_MC_IDENTITY, DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422};
use rav1d::include::dav1d::picture::Dav1dPicture;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Whether `bytes` look like an AVIF file (its `ftyp` box names AVIF).
pub fn is_avif(bytes: &[u8]) -> bool {
    // The main brand, or one of the brands it says it also fits: some
    // cameras and converters write `mif1` or `heic`-style main brands and
    // list `avif` after them.
    if bytes.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let size = bytes.get(0..4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize).clamp(16, 256).min(bytes.len());
    std::iter::once(8).chain((16..size).step_by(4)).filter_map(|i| bytes.get(i..i + 4)).any(|b| b == b"avif" || b == b"avis")
}

/// The picture, as RGBA. `max_pixels`: bigger pictures are refused before
/// anything is decoded (a small file can claim a huge one).
pub fn decode(bytes: &[u8], max_pixels: u64) -> Result<image::RgbaImage> {
    let parsed = avif_parse::read_avif(&mut std::io::Cursor::new(bytes)).map_err(|e| anyhow!("not an AVIF picture Whisker can open ({e:?})"))?;
    let color = av1(&parsed.primary_item, max_pixels)?;
    let mut rgba = color.to_rgba();
    // A separate see-through layer, when there is one (and it fits).
    if let Some(alpha) = parsed.alpha_item.as_deref()
        && let Ok(a) = av1(alpha, max_pixels)
        && a.w == color.w
        && a.h == color.h
    {
        for (i, p) in rgba.pixels_mut().enumerate() {
            let (x, y) = (i % color.w, i / color.w);
            let v = a.luma(x, y);
            p.0[3] = if a.full_range { v } else { limited(v) };
            if parsed.premultiplied_alpha && p.0[3] > 0 {
                for c in 0..3 {
                    p.0[c] = ((u16::from(p.0[c]) * 255 + u16::from(p.0[3]) / 2) / u16::from(p.0[3])).min(255) as u8;
                }
            }
        }
    }
    Ok(rgba)
}

/// Limited ("TV") range luma to full.
fn limited(v: u8) -> u8 {
    ((f32::from(v) - 16.0) * 255.0 / 219.0).round().clamp(0.0, 255.0) as u8
}

/// A decoded AV1 picture, its planes copied out at 8 bits.
struct Planes {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    /// How much smaller the colour planes are: 0 (none) or 1 (half), across and down.
    sx: usize,
    sy: usize,
    mono: bool,
    full_range: bool,
    matrix: u32,
}

impl Planes {
    fn luma(&self, x: usize, y: usize) -> u8 {
        self.y[y * self.w + x]
    }

    fn to_rgba(&self) -> image::RgbaImage {
        // YUV to RGB coefficients (Kr, Kb) for the matrix the file names;
        // BT.601 when it names none or one not handled here.
        let (kr, kb) = match self.matrix {
            m if m == DAV1D_MC_BT709 => (0.2126, 0.0722),
            m if m == DAV1D_MC_BT2020_NCL || m == DAV1D_MC_BT2020_CL => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        let identity = self.matrix == DAV1D_MC_IDENTITY;
        let kg = 1.0 - kr - kb;
        let cw = (self.w + self.sx) >> self.sx;
        let mut out = image::RgbaImage::new(self.w as u32, self.h as u32);
        for (i, p) in out.pixels_mut().enumerate() {
            let (x, y) = (i % self.w, i / self.w);
            let yy = f32::from(self.y[y * self.w + x]);
            let (u, v) = if self.mono {
                (128.0, 128.0)
            } else {
                let ci = (y >> self.sy) * cw + (x >> self.sx);
                (f32::from(self.u[ci]), f32::from(self.v[ci]))
            };
            let (yy, u, v) = if self.full_range { (yy, u - 128.0, v - 128.0) } else { ((yy - 16.0) * 255.0 / 219.0, (u - 128.0) * 255.0 / 224.0, (v - 128.0) * 255.0 / 224.0) };
            let (r, g, b) = if identity {
                // GBR stored as is.
                (v + 128.0, yy, u + 128.0)
            } else {
                let r = yy + 2.0 * (1.0 - kr) * v;
                let b = yy + 2.0 * (1.0 - kb) * u;
                let g = (yy - kr * r - kb * b) / kg;
                (r, g, b)
            };
            let c = |f: f32| f.round().clamp(0.0, 255.0) as u8;
            p.0 = [c(r), c(g), c(b), 255];
        }
        out
    }
}

/// Closes the decoder however it's left.
struct Decoder(Option<Dav1dContext>);

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.0.is_some() {
            // SAFETY: from `dav1d_open`, closed only here.
            unsafe { rav1d::src::lib::dav1d_close(Some(NonNull::from(&mut self.0))) };
        }
    }
}

/// Lets go of a picture however it's left.
struct Picture(Dav1dPicture);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: filled in by `dav1d_get_picture` (or still empty, which is allowed).
        unsafe { rav1d::src::lib::dav1d_picture_unref(Some(NonNull::from(&mut self.0))) };
    }
}

/// Decodes one AV1 picture (a still's OBUs).
fn av1(obus: &[u8], max_pixels: u64) -> Result<Planes> {
    use rav1d::src::lib as d;
    if obus.is_empty() {
        bail!("the AVIF picture is empty");
    }
    let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
    // SAFETY: `dav1d_default_settings` fills in every field.
    let mut settings = unsafe {
        d::dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).expect("not null"));
        settings.assume_init()
    };
    settings.n_threads = 1;
    settings.max_frame_delay = 1;
    settings.frame_size_limit = u32::try_from(max_pixels).unwrap_or(u32::MAX);
    let mut dec = Decoder(None);
    // SAFETY: both pointers are to live values of the right types.
    let r = unsafe { d::dav1d_open(Some(NonNull::from(&mut dec.0)), Some(NonNull::from(&mut settings))) };
    if r.0 != 0 || dec.0.is_none() {
        bail!("couldn't start the AV1 decoder");
    }
    let mut data = Dav1dData::default();
    // SAFETY: `data` is a live, empty Dav1dData; the buffer it hands back
    // is `obus.len()` bytes long.
    unsafe {
        let buf = d::dav1d_data_create(Some(NonNull::from(&mut data)), obus.len());
        if buf.is_null() {
            bail!("out of memory for the AVIF picture");
        }
        std::ptr::copy_nonoverlapping(obus.as_ptr(), buf, obus.len());
    }
    let ctx = || dec.0.clone();
    let mut pic = Picture(Dav1dPicture::default());
    let again = -(libc_eagain());
    let mut sent = false;
    for _ in 0..64 {
        if !sent {
            // SAFETY: the context is open; `data` is live.
            let r = unsafe { d::dav1d_send_data(ctx(), Some(NonNull::from(&mut data))) };
            if r.0 == 0 {
                sent = data.sz == 0;
            } else if r.0 != again {
                // SAFETY: `data` was made by `dav1d_data_create`.
                unsafe { d::dav1d_data_unref(Some(NonNull::from(&mut data))) };
                bail!("the AV1 picture couldn't be read (error {})", r.0);
            }
        }
        // SAFETY: the context is open; `pic` is live and empty.
        let r = unsafe { d::dav1d_get_picture(ctx(), Some(NonNull::from(&mut pic.0))) };
        if r.0 == 0 {
            break;
        }
        if r.0 != again {
            // SAFETY: as above.
            unsafe { d::dav1d_data_unref(Some(NonNull::from(&mut data))) };
            bail!("the AV1 picture couldn't be read (error {})", r.0);
        }
        if sent {
            // Everything sent, nothing more to come out.
            break;
        }
    }
    // SAFETY: as above (a no-op once it's all been sent).
    unsafe { d::dav1d_data_unref(Some(NonNull::from(&mut data))) };
    let p = &pic.0;
    let (w, h) = (usize::try_from(p.p.w).unwrap_or(0), usize::try_from(p.p.h).unwrap_or(0));
    if w == 0 || h == 0 || p.data[0].is_none() {
        bail!("the AV1 picture didn't decode");
    }
    if (w as u64) * (h as u64) > max_pixels {
        bail!("it's too big to show");
    }
    let (sx, sy, mono) = match p.p.layout {
        l if l == DAV1D_PIXEL_LAYOUT_I400 => (0, 0, true),
        l if l == DAV1D_PIXEL_LAYOUT_I420 => (1, 1, false),
        l if l == DAV1D_PIXEL_LAYOUT_I422 => (1, 0, false),
        _ => (0, 0, false),
    };
    let high = p.p.bpc > 8;
    let shift = (p.p.bpc - 8).max(0) as u32;
    // Copies a plane out, `pw` × `ph` samples, `stride` bytes a row.
    let plane = |ptr: NonNull<std::ffi::c_void>, pw: usize, ph: usize, stride: isize| -> Vec<u8> {
        let mut out = Vec::with_capacity(pw * ph);
        for row in 0..ph {
            // SAFETY: the decoder's plane holds `ph` rows `stride` bytes
            // apart, each at least `pw` samples (bytes, or u16s past 8 bits).
            unsafe {
                let start = ptr.as_ptr().cast::<u8>().offset(row as isize * stride);
                if high {
                    let s = std::slice::from_raw_parts(start.cast::<u16>(), pw);
                    out.extend(s.iter().map(|v| (v >> shift).min(255) as u8));
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(start, pw));
                }
            }
        }
        out
    };
    let y = plane(p.data[0].expect("checked"), w, h, p.stride[0]);
    let (cw, ch) = ((w + sx) >> sx, (h + sy) >> sy);
    let (u, v) = match (mono, p.data[1], p.data[2]) {
        (false, Some(u), Some(v)) => (plane(u, cw, ch, p.stride[1]), plane(v, cw, ch, p.stride[1])),
        _ => (Vec::new(), Vec::new()),
    };
    let mono = mono || u.is_empty();
    // SAFETY: a decoded picture's sequence header lives as long as it does.
    let (full_range, matrix) = p.seq_hdr.map(|s| unsafe { (s.as_ref().color_range != 0, s.as_ref().mtrx) }).unwrap_or((false, 2));
    Ok(Planes { w, h, y, u, v, sx, sy, mono, full_range, matrix })
}

/// EAGAIN as rav1d reports it (negated): the platform's own number.
fn libc_eagain() -> i32 {
    #[cfg(windows)]
    {
        11
    }
    #[cfg(not(windows))]
    {
        11 * i32::from(cfg!(any(target_os = "linux", target_os = "android"))) + 35 * i32::from(!cfg!(any(target_os = "linux", target_os = "android")))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tells_avif_apart() {
        assert!(super::is_avif(b"\0\0\0\x1cftypavif\0\0\0\0"));
        assert!(!super::is_avif(b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(super::is_avif(b"\0\0\0\x18ftypmif1\0\0\0\0mif1avif"));
        assert!(!super::is_avif(b"\0\0\0\x18ftypheic\0\0\0\0mif1heic"));
    }

    #[test]
    fn refuses_what_isnt_avif() {
        assert!(super::decode(b"\0\0\0\x1cftypavif\0\0\0\0garbage", 1 << 24).is_err());
    }
}

#[cfg(test)]
mod samples {
    /// Files made with ffmpeg (8- and 10-bit 4:2:0, 4:4:4, RGB stored as GBR),
    /// compared with the picture they were made from: `AVIF_SAMPLES` names
    /// their folder (with `ref.png`).
    #[test]
    #[ignore]
    fn decodes_samples() {
        let dir = std::path::PathBuf::from(std::env::var("AVIF_SAMPLES").unwrap());
        let reference = image::open(dir.join("ref.png")).unwrap().to_rgba8();
        for name in ["a8.avif", "a10.avif", "a444.avif"] {
            let img = super::decode(&std::fs::read(dir.join(name)).unwrap(), 1 << 26).unwrap();
            assert_eq!(img.dimensions(), reference.dimensions(), "{name}");
            let diff: u64 = img.as_raw().iter().zip(reference.as_raw()).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
            let mean = diff as f64 / img.as_raw().len() as f64;
            eprintln!("{name}: mean difference {mean:.2}");
            assert!(mean < 6.0, "{name} is off by {mean} on average");
        }
        // Stored as GBR (the identity matrix), as ffmpeg does for RGB input.
        let a = super::decode(&std::fs::read(dir.join("alpha.avif")).unwrap(), 1 << 26).unwrap();
        let p = a.get_pixel(10, 10).0;
        assert!(p[0] > 240 && p[1] < 15 && p[2] < 15, "{p:?}");
    }
}
