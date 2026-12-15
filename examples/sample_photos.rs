//! Generate sample "photos" for SnapInfo's screenshots and demos.
//!
//! Procedural landscapes (sky, sun, layered mountain ridges, a lake) saved
//! as JPEG with realistic but fictional EXIF metadata: a made-up camera and
//! lens brand, a description saying the image is generated, a CC0 notice
//! and no location. Nothing here comes from a real photograph.
//!
//! `cargo run --release --example sample_photos -- <output folder>`

use exif::experimental::Writer;
use exif::{Field, In, Rational, SRational, Tag, Value};
use image::codecs::jpeg::JpegEncoder;
use image::{ImageEncoder, RgbImage};
use std::io::Cursor;
use std::path::PathBuf;

const WIDTH: u32 = 3000;
const HEIGHT: u32 = 2000;

type Rgb = [f32; 3];

/// A mountain ridge: base height and roughness as a share of the image
/// height, and its colour before haze.
struct Ridge {
    base: f32,
    rough: f32,
    color: Rgb,
}

struct Scene {
    file: &'static str,
    title: &'static str,
    sky_top: Rgb,
    horizon: Rgb,
    /// Sun position (share of width, height), colour and strength.
    sun: (f32, f32),
    sun_color: Rgb,
    sun_glow: f32,
    ridges: Vec<Ridge>,
    /// Lake surface, as a share of the image height from the top.
    water: Option<f32>,
    stars: bool,
    seed: u32,
    shot: Shot,
}

/// Fictional camera settings written to EXIF.
struct Shot {
    camera: &'static str,
    lens: &'static str,
    /// Focal length range and widest apertures of the lens.
    spec: (u32, u32, f64, f64),
    focal: u32,
    f_number: f64,
    exposure: (u32, u32),
    iso: u16,
    bias: i32,
    date: &'static str,
}

fn main() {
    let out = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .expect("usage: sample_photos <output folder>");
    std::fs::create_dir_all(&out).expect("cannot create the output folder");
    for scene in scenes() {
        let img = render(&scene);
        let jpeg = with_exif(&encode(&img, 90), &scene);
        let path = out.join(scene.file);
        std::fs::write(&path, jpeg).expect("cannot write the image");
        println!("{}", path.display());
    }
}

// ---------------------------------------------------------------------------
// Rendering

fn render(s: &Scene) -> RgbImage {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    // Ridge heights per column, far to near.
    let ridges: Vec<Vec<f32>> = s
        .ridges
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (0..w)
                .map(|x| {
                    let t = x as f32 / w as f32;
                    let n = ridged(t * (4.0 + i as f32 * 3.0), s.seed + i as u32 * 97, 8);
                    (r.base - r.rough * n) * h as f32
                })
                .collect()
        })
        .collect();
    let sample = |x: usize, y: f32| -> Rgb {
        // Nearest ridge in front wins.
        for (i, r) in s.ridges.iter().enumerate().rev() {
            let top = ridges[i][x];
            if y >= top {
                let far = 1.0 - (i as f32 + 1.0) / (s.ridges.len() as f32 + 0.5);
                let haze = 0.04 + 0.62 * far.powf(1.3);
                // Lit ridge tops, darker slopes below.
                let below = (y - top) / h as f32;
                let shade = 0.82 + 0.3 * (-below / 0.03).exp();
                let rock =
                    1.0 + 0.06 * (fractal(x as f32 / 40.0 + y / 90.0, s.seed + i as u32, 3) - 0.5);
                return mix(scale(r.color, shade * rock), s.horizon, haze);
            }
        }
        sky(s, x as f32 / w as f32, y / h as f32)
    };
    let mut img = RgbImage::new(WIDTH, HEIGHT);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let (xu, yf) = (x as usize, y as f32);
        let mut c = match s.water {
            Some(water) if yf > water * h as f32 => {
                let surface = water * h as f32;
                let depth = (yf - surface) / (h as f32 - surface);
                let ripple =
                    (yf * 0.35 + 9.0 * (x as f32 * 0.004).sin()).sin() * (1.5 + 10.0 * depth);
                let mirrored = (2.0 * surface - yf + ripple).max(0.0);
                let xr = ((x as f32 + ripple * 0.6).clamp(0.0, w as f32 - 1.0)) as usize;
                let deep = scale(s.sky_top, 0.35);
                mix(scale(sample(xr, mirrored), 0.82), deep, 0.25 + 0.5 * depth)
            }
            _ => sample(xu, yf),
        };
        if s.stars && sky_visible(&ridges, xu, yf) && hash2(x, y, s.seed) > 0.9993 {
            let b = 0.5 + 0.5 * hash2(y, x, s.seed + 1);
            c = mix(c, [1.0, 1.0, 0.95], b);
        }
        // Vignette and film grain.
        let (dx, dy) = (x as f32 / w as f32 - 0.5, y as f32 / h as f32 - 0.5);
        let vignette = 1.0 - 0.45 * (dx * dx + dy * dy);
        let grain = (hash2(x, y, s.seed + 7) - 0.5) * 0.035;
        *px = image::Rgb(c.map(|v| ((v * vignette + grain).clamp(0.0, 1.0) * 255.0) as u8));
    }
    img
}

fn sky_visible(ridges: &[Vec<f32>], x: usize, y: f32) -> bool {
    ridges.iter().all(|r| y < r[x])
}

fn sky(s: &Scene, x: f32, y: f32) -> Rgb {
    let t = (y / s.water.unwrap_or(0.75)).clamp(0.0, 1.0).powf(1.4);
    let mut c = mix(s.sky_top, s.horizon, t);
    let aspect = WIDTH as f32 / HEIGHT as f32;
    let (dx, dy) = ((x - s.sun.0) * aspect, y - s.sun.1);
    let d2 = dx * dx + dy * dy;
    let glow = s.sun_glow * (-d2 / 0.02).exp() + 0.35 * s.sun_glow * (-d2 / 0.25).exp();
    c = mix(c, s.sun_color, glow.min(1.0));
    if d2 < 0.0009 {
        c = mix(s.sun_color, [1.0, 1.0, 0.97], 0.6);
    }
    // Thin high clouds.
    let cloud = fractal(x * 4.0 + y * 9.0, s.seed + 31, 5);
    let band = (-(y - 0.22).powi(2) / 0.01).exp();
    mix(
        c,
        mix(s.horizon, [1.0, 1.0, 1.0], 0.4),
        (cloud - 0.55).max(0.0) * band * 1.2,
    )
}

/// Sharp-crested noise for mountain ridges, in 0..1.
fn ridged(x: f32, seed: u32, octaves: u32) -> f32 {
    let (mut sum, mut amp, mut freq, mut norm) = (0.0, 1.0, 1.0, 0.0);
    for o in 0..octaves {
        let n = value_noise(x * freq, seed.wrapping_add(o * 1013));
        sum += amp * (1.0 - (2.0 * n - 1.0).abs());
        norm += amp;
        amp *= 0.48;
        freq *= 2.2;
    }
    sum / norm
}

/// 1-D fractal value noise in 0..1.
fn fractal(x: f32, seed: u32, octaves: u32) -> f32 {
    let (mut sum, mut amp, mut freq, mut norm) = (0.0, 1.0, 1.0, 0.0);
    for o in 0..octaves {
        sum += amp * value_noise(x * freq, seed.wrapping_add(o * 1013));
        norm += amp;
        amp *= 0.5;
        freq *= 2.1;
    }
    sum / norm
}

fn value_noise(x: f32, seed: u32) -> f32 {
    let i = x.floor();
    let f = x - i;
    let s = f * f * (3.0 - 2.0 * f);
    let a = hash2(i as i64 as u32, 0, seed);
    let b = hash2((i as i64 + 1) as u32, 0, seed);
    a + (b - a) * s
}

/// Hash to 0..1.
fn hash2(x: u32, y: u32, seed: u32) -> f32 {
    let mut h = x
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(y.wrapping_mul(0x85EB_CA77))
        .wrapping_add(seed.wrapping_mul(0xC2B2_AE3D));
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

fn scale(a: Rgb, k: f32) -> Rgb {
    a.map(|v| v * k)
}

fn encode(img: &RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .expect("JPEG encoding failed");
    out
}

// ---------------------------------------------------------------------------
// Metadata

fn with_exif(jpeg: &[u8], s: &Scene) -> Vec<u8> {
    let small = image::imageops::thumbnail(&render_small(s), 160, 107);
    let thumb = encode(&small, 80);
    let shot = &s.shot;
    let ascii = |t: &str| Value::Ascii(vec![t.as_bytes().to_vec()]);
    let r = |num: u32, denom: u32| Rational { num, denom };
    let rf = |v: f64| r((v * 100.0).round() as u32, 100);
    let primary = |tag, value| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    };
    let fields = vec![
        primary(Tag::Make, ascii("Example Camera Co.")),
        primary(Tag::Model, ascii(shot.camera)),
        primary(Tag::Software, ascii("SnapInfo sample generator")),
        primary(Tag::Artist, ascii("SnapInfo sample images")),
        primary(Tag::Copyright, ascii("CC0 1.0: no rights reserved")),
        primary(
            Tag::ImageDescription,
            ascii(&format!(
                "{} (generated sample, not a real photograph)",
                s.title
            )),
        ),
        primary(Tag::Orientation, Value::Short(vec![1])),
        primary(Tag::XResolution, Value::Rational(vec![r(300, 1)])),
        primary(Tag::YResolution, Value::Rational(vec![r(300, 1)])),
        primary(Tag::ResolutionUnit, Value::Short(vec![2])),
        primary(Tag::DateTime, ascii(shot.date)),
        primary(Tag::DateTimeOriginal, ascii(shot.date)),
        primary(Tag::DateTimeDigitized, ascii(shot.date)),
        primary(
            Tag::ExposureTime,
            Value::Rational(vec![r(shot.exposure.0, shot.exposure.1)]),
        ),
        primary(Tag::FNumber, Value::Rational(vec![rf(shot.f_number)])),
        primary(Tag::ExposureProgram, Value::Short(vec![3])),
        primary(Tag::PhotographicSensitivity, Value::Short(vec![shot.iso])),
        primary(
            Tag::ExposureBiasValue,
            Value::SRational(vec![SRational {
                num: shot.bias,
                denom: 3,
            }]),
        ),
        primary(Tag::MeteringMode, Value::Short(vec![5])),
        primary(Tag::Flash, Value::Short(vec![16])),
        primary(Tag::FocalLength, Value::Rational(vec![r(shot.focal, 1)])),
        primary(
            Tag::FocalLengthIn35mmFilm,
            Value::Short(vec![(shot.focal as f64 * 1.5).round() as u16]),
        ),
        primary(Tag::WhiteBalance, Value::Short(vec![0])),
        primary(Tag::ColorSpace, Value::Short(vec![1])),
        primary(Tag::PixelXDimension, Value::Long(vec![WIDTH])),
        primary(Tag::PixelYDimension, Value::Long(vec![HEIGHT])),
        primary(Tag::LensMake, ascii("Example Camera Co.")),
        primary(Tag::LensModel, ascii(shot.lens)),
        primary(
            Tag::LensSpecification,
            Value::Rational(vec![
                r(shot.spec.0, 1),
                r(shot.spec.1, 1),
                rf(shot.spec.2),
                rf(shot.spec.3),
            ]),
        ),
        primary(Tag::BodySerialNumber, ascii("SAMPLE-0001")),
        Field {
            tag: Tag::Compression,
            ifd_num: In::THUMBNAIL,
            value: Value::Short(vec![6]),
        },
    ];
    let mut w = Writer::new();
    for f in &fields {
        w.push_field(f);
    }
    w.set_jpeg(&thumb, In::THUMBNAIL);
    let mut tiff = Cursor::new(Vec::new());
    w.write(&mut tiff, false).expect("EXIF encoding failed");
    let tiff = tiff.into_inner();

    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
    out.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// A quick low-resolution render for the EXIF thumbnail.
fn render_small(s: &Scene) -> RgbImage {
    let full = render(s);
    image::imageops::thumbnail(&full, 480, 320)
}

// ---------------------------------------------------------------------------
// The samples

fn scenes() -> Vec<Scene> {
    let ec1 = "EC-1";
    let ec7 = "EC-7";
    let zoom = ("EC 16-55mm F2.8", (16, 55, 2.8, 2.8));
    let prime = ("EC 56mm F1.2", (56, 56, 1.2, 1.2));
    let tele = ("EC 100-400mm F4.5-5.6", (100, 400, 4.5, 5.6));
    let shot = |camera,
                (lens, spec): (&'static str, (u32, u32, f64, f64)),
                focal,
                f_number,
                exposure,
                iso,
                bias,
                date| Shot {
        camera,
        lens,
        spec,
        focal,
        f_number,
        exposure,
        iso,
        bias,
        date,
    };
    vec![
        Scene {
            file: "alpine-lake-dawn.jpg",
            title: "Alpine lake at dawn",
            sky_top: [0.16, 0.25, 0.48],
            horizon: [0.98, 0.72, 0.52],
            sun: (0.62, 0.50),
            sun_color: [1.0, 0.80, 0.55],
            sun_glow: 0.9,
            ridges: vec![
                Ridge {
                    base: 0.47,
                    rough: 0.20,
                    color: [0.42, 0.40, 0.55],
                },
                Ridge {
                    base: 0.55,
                    rough: 0.14,
                    color: [0.24, 0.26, 0.36],
                },
                Ridge {
                    base: 0.62,
                    rough: 0.08,
                    color: [0.10, 0.13, 0.16],
                },
            ],
            water: Some(0.64),
            stars: false,
            seed: 11,
            shot: shot(ec1, zoom, 23, 8.0, (1, 125), 200, 0, "2025:07:12 05:48:21"),
        },
        Scene {
            file: "valley-noon.jpg",
            title: "Green valley at noon",
            sky_top: [0.18, 0.42, 0.78],
            horizon: [0.72, 0.84, 0.95],
            sun: (0.20, 0.08),
            sun_color: [1.0, 0.98, 0.90],
            sun_glow: 0.5,
            ridges: vec![
                Ridge {
                    base: 0.42,
                    rough: 0.22,
                    color: [0.45, 0.55, 0.70],
                },
                Ridge {
                    base: 0.58,
                    rough: 0.16,
                    color: [0.22, 0.42, 0.25],
                },
                Ridge {
                    base: 0.78,
                    rough: 0.12,
                    color: [0.16, 0.32, 0.14],
                },
            ],
            water: None,
            stars: false,
            seed: 23,
            shot: shot(
                ec1,
                zoom,
                16,
                11.0,
                (1, 500),
                100,
                -1,
                "2025:07:12 12:31:07",
            ),
        },
        Scene {
            file: "desert-dusk.jpg",
            title: "Desert ridges at dusk",
            sky_top: [0.30, 0.18, 0.42],
            horizon: [1.0, 0.55, 0.30],
            sun: (0.48, 0.60),
            sun_color: [1.0, 0.60, 0.25],
            sun_glow: 1.0,
            ridges: vec![
                Ridge {
                    base: 0.60,
                    rough: 0.10,
                    color: [0.55, 0.30, 0.28],
                },
                Ridge {
                    base: 0.70,
                    rough: 0.08,
                    color: [0.35, 0.17, 0.15],
                },
                Ridge {
                    base: 0.82,
                    rough: 0.06,
                    color: [0.15, 0.07, 0.07],
                },
            ],
            water: None,
            stars: false,
            seed: 37,
            shot: shot(
                ec7,
                tele,
                280,
                8.0,
                (1, 250),
                400,
                -2,
                "2024:10:03 19:12:44",
            ),
        },
        Scene {
            file: "night-peaks.jpg",
            title: "Stars over the peaks",
            sky_top: [0.02, 0.03, 0.09],
            horizon: [0.10, 0.14, 0.30],
            sun: (0.75, 0.05),
            sun_color: [0.75, 0.80, 0.95],
            sun_glow: 0.15,
            ridges: vec![
                Ridge {
                    base: 0.58,
                    rough: 0.24,
                    color: [0.06, 0.07, 0.12],
                },
                Ridge {
                    base: 0.74,
                    rough: 0.12,
                    color: [0.02, 0.02, 0.04],
                },
            ],
            water: None,
            stars: true,
            seed: 41,
            shot: shot(ec7, prime, 56, 1.2, (15, 1), 3200, 0, "2024:08:11 23:40:02"),
        },
        Scene {
            file: "misty-fjord.jpg",
            title: "Misty fjord",
            sky_top: [0.55, 0.62, 0.68],
            horizon: [0.86, 0.88, 0.88],
            sun: (0.30, 0.30),
            sun_color: [1.0, 0.98, 0.92],
            sun_glow: 0.35,
            ridges: vec![
                Ridge {
                    base: 0.40,
                    rough: 0.30,
                    color: [0.55, 0.60, 0.64],
                },
                Ridge {
                    base: 0.50,
                    rough: 0.24,
                    color: [0.33, 0.40, 0.44],
                },
                Ridge {
                    base: 0.58,
                    rough: 0.14,
                    color: [0.16, 0.22, 0.24],
                },
            ],
            water: Some(0.60),
            stars: false,
            seed: 53,
            shot: shot(
                ec1,
                prime,
                56,
                2.8,
                (1, 1000),
                160,
                1,
                "2025:05:19 09:05:55",
            ),
        },
        Scene {
            file: "autumn-hills.jpg",
            title: "Autumn hills",
            sky_top: [0.25, 0.45, 0.75],
            horizon: [0.95, 0.85, 0.70],
            sun: (0.85, 0.35),
            sun_color: [1.0, 0.85, 0.60],
            sun_glow: 0.6,
            ridges: vec![
                Ridge {
                    base: 0.50,
                    rough: 0.12,
                    color: [0.50, 0.45, 0.50],
                },
                Ridge {
                    base: 0.62,
                    rough: 0.10,
                    color: [0.62, 0.32, 0.12],
                },
                Ridge {
                    base: 0.80,
                    rough: 0.10,
                    color: [0.48, 0.18, 0.08],
                },
            ],
            water: None,
            stars: false,
            seed: 67,
            shot: shot(ec7, zoom, 35, 5.6, (1, 320), 200, 0, "2024:10:21 16:22:30"),
        },
        Scene {
            file: "glacier-lake.jpg",
            title: "Glacier lake",
            sky_top: [0.12, 0.35, 0.70],
            horizon: [0.65, 0.80, 0.92],
            sun: (0.12, 0.12),
            sun_color: [1.0, 1.0, 0.95],
            sun_glow: 0.45,
            ridges: vec![
                Ridge {
                    base: 0.40,
                    rough: 0.26,
                    color: [0.85, 0.88, 0.92],
                },
                Ridge {
                    base: 0.52,
                    rough: 0.12,
                    color: [0.30, 0.36, 0.40],
                },
            ],
            water: Some(0.55),
            stars: false,
            seed: 79,
            shot: shot(
                ec1,
                tele,
                135,
                8.0,
                (1, 640),
                100,
                -1,
                "2025:08:02 11:14:09",
            ),
        },
        Scene {
            file: "coastal-sunset.jpg",
            title: "Coastal sunset",
            sky_top: [0.20, 0.22, 0.45],
            horizon: [1.0, 0.62, 0.40],
            sun: (0.35, 0.56),
            sun_color: [1.0, 0.70, 0.35],
            sun_glow: 1.0,
            ridges: vec![Ridge {
                base: 0.58,
                rough: 0.05,
                color: [0.18, 0.12, 0.18],
            }],
            water: Some(0.585),
            stars: false,
            seed: 83,
            shot: shot(ec7, zoom, 55, 11.0, (1, 60), 100, -1, "2025:06:28 21:03:17"),
        },
    ]
}
