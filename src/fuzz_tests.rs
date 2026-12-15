//! Mutation tests: every parser must survive damaged input without
//! panicking, hanging or allocating without bound.
//!
//! Valid samples of each supported container are built in memory, then
//! mutated deterministically (bit flips, "interesting" values written over
//! offsets and counts, truncation, splicing). Each mutant goes through
//! format detection, both metadata parsers, preview/thumbnail extraction
//! and the sparse file reader.
//! A fixed PRNG seed keeps failures reproducible. For a longer run:
//! `SNAPINFO_FUZZ_ITERATIONS=30000 SNAPINFO_FUZZ_SEED=7 cargo test --release fuzz`.

use crate::format::FileFormat;
use crate::metadata::native::tests::{f, jpeg_with_exif, sample_fields, tiff_blob};
use crate::metadata::{self, exiftool};
use crate::preview;
use exif::experimental::Writer;
use exif::{Field, In, Tag, Value};
use image::{DynamicImage, ImageFormat, RgbaImage};
use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

/// xorshift64*: tiny, deterministic, good enough to pick mutations.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn small_jpeg(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, image::Rgba([180, 90, 30, 255]));
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .to_rgb8()
        .write_to(&mut out, ImageFormat::Jpeg)
        .unwrap();
    out.into_inner()
}

fn small_png() -> Vec<u8> {
    let img = RgbaImage::from_pixel(9, 7, image::Rgba([0, 0, 255, 128]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

/// TIFF with EXIF fields, a JPEG thumbnail in IFD1 and uncompressed RGB
/// strips in IFD0: exercises the IFD walker's JPEG and RGB paths.
fn rich_tiff(little_endian: bool) -> Vec<u8> {
    let thumb = small_jpeg(16, 12);
    let pixels = vec![128u8; 8 * 4 * 3];
    let strips: [&[u8]; 1] = [&pixels];
    let mut fields = sample_fields();
    fields.extend([
        f(Tag::ImageWidth, Value::Long(vec![8])),
        f(Tag::ImageLength, Value::Long(vec![4])),
        f(Tag::BitsPerSample, Value::Short(vec![8, 8, 8])),
        f(Tag::Compression, Value::Short(vec![1])),
        f(Tag::PhotometricInterpretation, Value::Short(vec![2])),
        f(Tag::SamplesPerPixel, Value::Short(vec![3])),
        f(Tag::RowsPerStrip, Value::Long(vec![4])),
        f(Tag::Orientation, Value::Short(vec![6])),
    ]);
    let thumb_fields = [Field {
        tag: Tag::Compression,
        ifd_num: In::THUMBNAIL,
        value: Value::Short(vec![6]),
    }];
    let mut w = Writer::new();
    for fl in fields.iter().chain(&thumb_fields) {
        w.push_field(fl);
    }
    w.set_strips(&strips, In::PRIMARY);
    w.set_jpeg(&thumb, In::THUMBNAIL);
    let mut buf = Cursor::new(Vec::new());
    w.write(&mut buf, little_endian).unwrap();
    buf.into_inner()
}

fn samples() -> Vec<(&'static str, FileFormat, Vec<u8>)> {
    let exif = tiff_blob(&sample_fields());
    let tiff = rich_tiff(false);

    let mut jpeg = jpeg_with_exif(&tiff);
    // Put a real image after the EXIF segment so decoding is exercised too.
    jpeg.truncate(jpeg.len() - 2);
    jpeg.extend_from_slice(&small_jpeg(24, 16)[2..]);

    let mut rw2 = rich_tiff(true);
    rw2[..4].copy_from_slice(b"IIU\0");

    let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
    raf.resize(100, 0);
    raf[84..88].copy_from_slice(&100u32.to_be_bytes());
    raf[88..92].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
    raf.extend_from_slice(&jpeg);

    let mut cr3 = b"\0\0\0\x18ftypcrx \0\0\0\x01crx isom".to_vec();
    let prvw = small_jpeg(20, 10);
    for (name, payload) in [(b"CMT1", &exif), (b"CMT2", &exif), (b"PRVW", &prvw)] {
        cr3.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        cr3.extend_from_slice(name);
        cr3.extend_from_slice(payload);
    }

    let json = br#"[{"SourceFile":"x.jpg","IFD0:Make":"Canon","ExifIFD:FNumber":2.8,
        "GPS:GPSLatitude":"51 deg 30' 0.00\" N","ExifTool:Warning":"odd",
        "MakerNotes:Thing":[1,2,{"a":null}],"Composite:Lens":"RF 50mm"}]"#
        .to_vec();

    vec![
        ("jpeg", FileFormat::Jpeg, jpeg),
        ("tiff", FileFormat::Tiff, tiff),
        ("rw2", FileFormat::Rw2, rw2),
        ("raf", FileFormat::Raf, raf),
        ("cr3", FileFormat::Cr3, cr3),
        ("png", FileFormat::Png, small_png()),
        ("exiftool-json", FileFormat::Unknown, json),
    ]
}

/// Values that tend to break offset/length arithmetic.
const INTERESTING: [u32; 10] = [
    0,
    1,
    0x7F,
    0xFF,
    0x7FFF,
    0xFFFF,
    0x7FFF_FFFF,
    0x8000_0000,
    0xFFFF_FFF0,
    0xFFFF_FFFF,
];

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut d = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        if d.is_empty() {
            break;
        }
        match rng.below(6) {
            0 => {
                let i = rng.below(d.len());
                d[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = rng.below(d.len());
                d[i] = rng.next() as u8;
            }
            2 => {
                // Overwrite 2 or 4 bytes (offsets, counts) with an edge value.
                let v = INTERESTING[rng.below(INTERESTING.len())];
                let width = if rng.below(2) == 0 { 2 } else { 4 };
                let bytes = if rng.below(2) == 0 {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                };
                let i = rng.below(d.len());
                for (k, b) in bytes[..width].iter().enumerate() {
                    if let Some(slot) = d.get_mut(i + k) {
                        *slot = *b;
                    }
                }
            }
            3 => d.truncate(rng.below(d.len())),
            4 => {
                // Duplicate a chunk (repeated IFDs/boxes/segments).
                let a = rng.below(d.len());
                let b = (a + rng.below(64)).min(d.len());
                let chunk = d[a..b].to_vec();
                let at = rng.below(d.len());
                d.splice(at..at, chunk);
            }
            _ => {
                let a = rng.below(d.len());
                let b = (a + 1 + rng.below(32)).min(d.len());
                d.drain(a..b);
            }
        }
    }
    d
}

fn exercise(name: &str, format: FileFormat, data: &[u8]) {
    let start = Instant::now();
    if name == "exiftool-json" {
        let _ = exiftool::parse_json(data, FileFormat::Jpeg);
    } else {
        let detected = FileFormat::detect(data, None);
        for fmt in [format, detected] {
            let _ = metadata::native::read(data, fmt);
            let _ = preview::generate(data, fmt, 64);
            let _ = preview::thumbnail(data, fmt, 32);
        }
        let _ = preview::tiff::embedded_jpegs(data);
        for rgb in preview::tiff::embedded_rgb(data) {
            let _ = rgb.pixels(data);
        }
        let _ = metadata::read_native(Path::new("x.bin"), data);
        // The sparse reader plans from the same hostile structures; the
        // parsers must also cope with what it leaves unread (zeros).
        for ext in ["raf", "nef", "cr3"] {
            let sparse = crate::source::sparse_copy(data, Some(ext));
            let fmt = FileFormat::detect(&sparse, Some(ext));
            let _ = metadata::native::read(&sparse, fmt);
            let _ = preview::generate(&sparse, fmt, 64);
        }
    }
    // Inputs are a few KB; anything slow means a loop or size cap failed.
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{name}: mutant took {:?}",
        start.elapsed()
    );
}

#[test]
fn samples_are_valid() {
    for (name, format, data) in samples() {
        if name == "exiftool-json" {
            assert!(exiftool::parse_json(&data, format).is_ok());
            continue;
        }
        assert_eq!(FileFormat::detect(&data, None), format, "{name}");
        assert!(
            matches!(
                preview::generate(&data, format, 64),
                preview::Outcome::Ready(_)
            ),
            "{name}: sample should have a preview"
        );
    }
    assert!(!preview::tiff::embedded_rgb(&rich_tiff(false)).is_empty());
    assert!(!preview::tiff::embedded_jpegs(&rich_tiff(false)).is_empty());
}

#[test]
fn mutated_inputs_never_panic_or_hang() {
    let iterations: usize = std::env::var("SNAPINFO_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    let seed: u64 = std::env::var("SNAPINFO_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x5EED_CAFE_F00D_0001);
    let mut rng = Rng(seed | 1);
    for (name, format, base) in samples() {
        for i in 0..iterations {
            let data = mutate(&mut rng, &base);
            let result = std::panic::catch_unwind(|| exercise(name, format, &data));
            if result.is_err() {
                let path = std::env::temp_dir().join(format!("snapinfo-crash-{name}-{i}.bin"));
                let _ = std::fs::write(&path, &data);
                panic!("{name}: mutant {i} panicked; saved to {}", path.display());
            }
        }
    }
}
