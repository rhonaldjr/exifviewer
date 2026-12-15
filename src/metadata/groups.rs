//! Assignment of tags to display groups, and their order within a group.

use serde::{Deserialize, Serialize};

/// Display groups, in the order they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Group {
    Camera,
    Lens,
    Exposure,
    DateTime,
    Image,
    Gps,
    Description,
    MakerNotes,
    Thumbnail,
    File,
    Other,
}

impl Group {
    pub const ALL: [Group; 11] = [
        Group::Camera,
        Group::Lens,
        Group::Exposure,
        Group::DateTime,
        Group::Image,
        Group::Gps,
        Group::Description,
        Group::MakerNotes,
        Group::Thumbnail,
        Group::File,
        Group::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Group::Camera => "Camera",
            Group::Lens => "Lens",
            Group::Exposure => "Exposure",
            Group::DateTime => "Date & Time",
            Group::Image => "Image",
            Group::Gps => "GPS",
            Group::Description => "Description",
            Group::MakerNotes => "Maker Notes",
            Group::Thumbnail => "Thumbnail",
            Group::File => "File",
            Group::Other => "Other",
        }
    }
}

// Tags listed in priority order: earlier entries are shown first.
const CAMERA: &[&str] = &[
    "Make",
    "Model",
    "BodySerialNumber",
    "CameraOwnerName",
    "Software",
    "HostComputer",
    "UniqueCameraModel",
];
const LENS: &[&str] = &[
    "LensModel",
    "LensMake",
    "LensSpecification",
    "LensSerialNumber",
    "FocalLength",
    "FocalLengthIn35mmFilm",
    "MaxApertureValue",
    "DigitalZoomRatio",
];
const EXPOSURE: &[&str] = &[
    "ExposureTime",
    "FNumber",
    "PhotographicSensitivity",
    "ExposureProgram",
    "ExposureMode",
    "ExposureBiasValue",
    "MeteringMode",
    "Flash",
    "WhiteBalance",
    "LightSource",
    "SceneCaptureType",
    "ShutterSpeedValue",
    "ApertureValue",
    "BrightnessValue",
    "SensitivityType",
    "StandardOutputSensitivity",
    "RecommendedExposureIndex",
    "ISOSpeed",
    "ISOSpeedLatitudeyyy",
    "ISOSpeedLatitudezzz",
    "ExposureIndex",
    "SubjectDistance",
    "SubjectDistanceRange",
    "SubjectArea",
    "SubjectLocation",
    "FlashEnergy",
    "GainControl",
    "Contrast",
    "Saturation",
    "Sharpness",
    "CustomRendered",
    "SceneType",
    "SensingMethod",
    "FileSource",
    "SpectralSensitivity",
    "OECF",
    "SpatialFrequencyResponse",
    "DeviceSettingDescription",
    "FocalPlaneXResolution",
    "FocalPlaneYResolution",
    "FocalPlaneResolutionUnit",
    "CompositeImage",
    "SourceImageNumberOfCompositeImage",
    "SourceExposureTimesOfCompositeImage",
    "Temperature",
    "Humidity",
    "Pressure",
    "WaterDepth",
    "Acceleration",
    "CameraElevationAngle",
];
const DATETIME: &[&str] = &[
    "DateTimeOriginal",
    "OffsetTimeOriginal",
    "SubSecTimeOriginal",
    "DateTimeDigitized",
    "OffsetTimeDigitized",
    "SubSecTimeDigitized",
    "DateTime",
    "OffsetTime",
    "SubSecTime",
];
const IMAGE: &[&str] = &[
    "PixelXDimension",
    "PixelYDimension",
    "ImageWidth",
    "ImageLength",
    "Orientation",
    "XResolution",
    "YResolution",
    "ResolutionUnit",
    "ColorSpace",
    "Compression",
    "BitsPerSample",
    "SamplesPerPixel",
    "PhotometricInterpretation",
    "PlanarConfiguration",
    "YCbCrPositioning",
    "YCbCrSubSampling",
    "YCbCrCoefficients",
    "ComponentsConfiguration",
    "CompressedBitsPerPixel",
    "Gamma",
    "WhitePoint",
    "PrimaryChromaticities",
    "ReferenceBlackWhite",
    "TransferFunction",
    "ImageUniqueID",
    "ExifVersion",
    "FlashpixVersion",
    "InteroperabilityIndex",
    "InteroperabilityVersion",
    "RelatedImageFileFormat",
    "RelatedImageWidth",
    "RelatedImageLength",
];
const DESCRIPTION: &[&str] = &[
    "ImageDescription",
    "Artist",
    "Copyright",
    "UserComment",
    "ImageTitle",
    "Photographer",
    "ImageEditor",
    "RelatedSoundFile",
];
const GPS_FIRST: &[&str] = &[
    "GPSPosition",
    "GPSLatitude",
    "GPSLongitude",
    "GPSAltitude",
    "GPSDateStamp",
    "GPSTimeStamp",
];

/// Decide the group for a tag by its machine name and where it was found.
/// `thumbnail` is true for tags of IFD1 (the embedded thumbnail image).
pub fn classify(name: &str, is_gps_context: bool, thumbnail: bool) -> Group {
    if is_gps_context || name.starts_with("GPS") {
        return Group::Gps;
    }
    if name == "MakerNote" {
        return Group::MakerNotes;
    }
    if thumbnail {
        return Group::Thumbnail;
    }
    let lists: [(&[&str], Group); 6] = [
        (CAMERA, Group::Camera),
        (LENS, Group::Lens),
        (EXPOSURE, Group::Exposure),
        (DATETIME, Group::DateTime),
        (IMAGE, Group::Image),
        (DESCRIPTION, Group::Description),
    ];
    for (list, group) in lists {
        if list.contains(&name) {
            return group;
        }
    }
    Group::Other
}

/// Sort key of a tag inside its group: listed tags first, in list order.
pub fn priority(group: Group, name: &str) -> usize {
    let list: &[&str] = match group {
        Group::Camera => CAMERA,
        Group::Lens => LENS,
        Group::Exposure => EXPOSURE,
        Group::DateTime => DATETIME,
        Group::Image => IMAGE,
        Group::Description => DESCRIPTION,
        Group::Gps => GPS_FIRST,
        Group::File => &["FileName", "Directory", "FileSize", "FileType"],
        _ => &[],
    };
    list.iter().position(|n| *n == name).unwrap_or(list.len())
}

/// Friendlier labels than the specification names for the most common tags.
pub fn label_override(name: &str) -> Option<&'static str> {
    Some(match name {
        "Make" => "Camera make",
        "Model" => "Camera model",
        "FNumber" => "Aperture",
        "PhotographicSensitivity" => "ISO",
        "ExposureBiasValue" => "Exposure compensation",
        "DateTimeOriginal" => "Date taken",
        "DateTimeDigitized" => "Date digitized",
        "DateTime" => "Date modified",
        "PixelXDimension" => "Image width",
        "PixelYDimension" => "Image height",
        "ImageLength" => "Image height",
        "FocalLengthIn35mmFilm" => "Focal length (35 mm equiv.)",
        "MaxApertureValue" => "Maximum aperture",
        "ApertureValue" => "Aperture (APEX)",
        "ShutterSpeedValue" => "Shutter speed (APEX)",
        "BrightnessValue" => "Brightness (APEX)",
        "FocalLength" => "Focal length",
        "Software" => "Software / firmware",
        "Orientation" => "Orientation",
        "XResolution" => "X resolution",
        "YResolution" => "Y resolution",
        "ResolutionUnit" => "Resolution unit",
        "ColorSpace" => "Color space",
        "Compression" => "Compression",
        "YCbCrPositioning" => "YCbCr positioning",
        "ComponentsConfiguration" => "Components configuration",
        "CompressedBitsPerPixel" => "Compressed bits per pixel",
        "ExifVersion" => "EXIF version",
        "FlashpixVersion" => "Flashpix version",
        "InteroperabilityIndex" => "Interoperability index",
        "InteroperabilityVersion" => "Interoperability version",
        "CustomRendered" => "Custom rendering",
        "ImageWidth" => "Image width",
        _ => return None,
    })
}

/// Turn a CamelCase tag name into words: `LensID` -> `Lens ID`,
/// `FocalLengthIn35mmFormat` -> `Focal length in 35mm format`.
pub fn humanize(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| chars[j]);
        let next = chars.get(i + 1).copied();
        let boundary = match prev {
            None => false,
            Some(p) => {
                (c.is_uppercase() && p.is_lowercase())
                    || (c.is_uppercase()
                        && p.is_uppercase()
                        && next.is_some_and(|n| n.is_lowercase()))
                    || (c.is_ascii_digit()
                        && p.is_alphabetic()
                        && !cur.chars().all(|x| x.is_uppercase()))
            }
        };
        if boundary && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let acronym = w.chars().filter(|c| c.is_uppercase()).count() > 1;
            if i == 0 || acronym {
                w.clone()
            } else {
                w.to_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tags() {
        assert_eq!(classify("Make", false, false), Group::Camera);
        assert_eq!(classify("LensModel", false, false), Group::Lens);
        assert_eq!(classify("FNumber", false, false), Group::Exposure);
        assert_eq!(classify("GPSLatitude", true, false), Group::Gps);
        assert_eq!(classify("MakerNote", false, false), Group::MakerNotes);
        assert_eq!(classify("XResolution", false, true), Group::Thumbnail);
        assert_eq!(classify("Tag(Exif, 1234)", false, false), Group::Other);
    }

    #[test]
    fn humanizes_names() {
        assert_eq!(humanize("LensID"), "Lens ID");
        assert_eq!(humanize("ShutterCount"), "Shutter count");
        assert_eq!(
            humanize("FocalLengthIn35mmFormat"),
            "Focal length in 35mm format"
        );
        assert_eq!(humanize("GPSLatitude"), "GPS latitude");
        assert_eq!(humanize("ISO"), "ISO");
        assert_eq!(humanize("AFPointsInFocus"), "AF points in focus");
    }

    #[test]
    fn priorities_follow_list_order() {
        assert!(priority(Group::Camera, "Make") < priority(Group::Camera, "Model"));
        assert!(priority(Group::Camera, "Model") < priority(Group::Camera, "Unknown"));
    }
}
