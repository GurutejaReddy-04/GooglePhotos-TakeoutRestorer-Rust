use crate::error::AppError;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq)]
pub struct GpsCoordinate {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: Option<f64>,
}

impl GpsCoordinate {
    pub fn is_null_island(&self) -> bool {
        self.latitude.abs() < f64::EPSILON && self.longitude.abs() < f64::EPSILON
    }

    pub fn is_real(&self) -> bool {
        !self.is_null_island()
    }

    pub fn is_valid(&self) -> bool {
        self.latitude.is_finite()
            && self.longitude.is_finite()
            && (-90.0..=90.0).contains(&self.latitude)
            && (-180.0..=180.0).contains(&self.longitude)
            && self.is_real()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMetadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub taken_timestamp: i64,
    pub gps: Option<GpsCoordinate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TakeoutJson {
    title: Option<String>,
    description: Option<String>,
    photo_taken_time: Option<TimestampData>,
    geo_data_exif: Option<GeoData>,
    geo_data: Option<GeoData>,
}

#[derive(Deserialize)]
struct TimestampData {
    timestamp: String,
}

#[derive(Deserialize)]
struct GeoData {
    latitude: f64,
    longitude: f64,
    #[serde(default)]
    altitude: Option<f64>,
}

pub fn parse(bytes: &[u8]) -> Result<ParsedMetadata, AppError> {
    if bytes.len() > 10_000_000 {
        return Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON file too large",
        )));
    }

    let raw: TakeoutJson = serde_json::from_slice(bytes)?;

    let timestamp_str = raw.photo_taken_time.ok_or(AppError::NoTimestamp)?.timestamp;
    let taken_timestamp = timestamp_str
        .parse::<i64>()
        .map_err(|_| AppError::NoTimestamp)?;

    if taken_timestamp == 0 {
        return Err(AppError::NoTimestamp);
    }

    let to_valid_gps = |g: GeoData| -> Option<GpsCoordinate> {
        let coord = GpsCoordinate {
            latitude: g.latitude,
            longitude: g.longitude,
            altitude: g.altitude.filter(|a| a.is_finite()),
        };
        coord.is_valid().then_some(coord)
    };
    let gps = raw
        .geo_data_exif
        .and_then(to_valid_gps)
        .or_else(|| raw.geo_data.and_then(to_valid_gps));

    Ok(ParsedMetadata {
        title: raw.title.filter(|s| !s.is_empty()),
        description: raw.description.filter(|s| !s.is_empty()),
        taken_timestamp,
        gps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_json() {
        let json = r#"{
            "title": "photo.jpg",
            "description": "A nice photo",
            "photoTakenTime": {
                "timestamp": "1610000000",
                "formatted": "Jan 7, 2021, 6:13:20 AM UTC"
            },
            "geoData": {
                "latitude": 40.7128,
                "longitude": -74.0060,
                "altitude": 10.0,
                "latitudeSpan": 0.0,
                "longitudeSpan": 0.0
            },
            "geoDataExif": {
                "latitude": 40.7130,
                "longitude": -74.0065,
                "altitude": 12.0,
                "latitudeSpan": 0.0,
                "longitudeSpan": 0.0
            }
        }"#;

        let parsed = parse(json.as_bytes()).unwrap();
        assert_eq!(parsed.taken_timestamp, 1610000000);
        assert_eq!(parsed.title, Some("photo.jpg".to_string()));

        let gps = parsed.gps.unwrap();
        assert_eq!(gps.latitude, 40.7130); // Prefers geoDataExif
    }

    #[test]
    fn test_missing_timestamp() {
        let json = r#"{
            "title": "photo.jpg"
        }"#;

        let err = parse(json.as_bytes()).unwrap_err();
        assert!(matches!(err, AppError::NoTimestamp));
    }

    #[test]
    fn test_null_island_geo_data_omitted() {
        let json = r#"{
            "title": "photo.jpg",
            "photoTakenTime": { "timestamp": "1610000000" },
            "geoData": { "latitude": 0.0, "longitude": 0.0, "altitude": 0.0 },
            "geoDataExif": { "latitude": 0.0, "longitude": 0.0, "altitude": 0.0 }
        }"#;
        let parsed = parse(json.as_bytes()).unwrap();
        assert!(
            parsed.gps.is_none(),
            "Null Island (0, 0) must not be treated as real GPS"
        );
    }

    #[test]
    fn test_null_island_exif_falls_back_to_valid_geo_data() {
        let json = r#"{
            "title": "photo.jpg",
            "photoTakenTime": { "timestamp": "1610000000" },
            "geoData": { "latitude": 40.7128, "longitude": -74.0060, "altitude": 10.0 },
            "geoDataExif": { "latitude": 0.0, "longitude": 0.0, "altitude": 0.0 }
        }"#;
        let parsed = parse(json.as_bytes()).unwrap();
        let gps = parsed
            .gps
            .expect("Should fall back to valid geoData when geoDataExif is (0, 0)");
        assert_eq!(gps.latitude, 40.7128);
        assert_eq!(gps.longitude, -74.0060);
    }

    #[test]
    fn test_out_of_range_gps_rejected() {
        let json = r#"{
            "title": "photo.jpg",
            "photoTakenTime": { "timestamp": "1610000000" },
            "geoData": { "latitude": 999.0, "longitude": -999.0, "altitude": 0.0 }
        }"#;
        let parsed = parse(json.as_bytes()).unwrap();
        assert!(parsed.gps.is_none());
    }
}
