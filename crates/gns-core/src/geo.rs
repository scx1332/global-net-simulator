//! Geographic mode: locations, great-circle distance and the delay formula
//! (design section 14).

use serde::{Deserialize, Serialize};

/// Mean Earth radius in km (IUGG mean radius R1).
pub const EARTH_RADIUS_KM: f64 = 6371.0088;
/// Default signal speed in fibre, km/s: c / 1.468 (group index of standard
/// single-mode fibre near 1550 nm).
pub const DEFAULT_FIBRE_SPEED_KM_S: f64 = 204_190.0;
/// Default ratio of cable path length to great-circle distance (assumption).
pub const DEFAULT_ROUTE_FACTOR: f64 = 1.3;

/// A point on Earth in degrees.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeoPoint {
    /// Latitude, degrees north, -90..90.
    pub lat: f64,
    /// Longitude, degrees east, -180..180.
    pub lon: f64,
}

impl GeoPoint {
    /// Checks the ranges.
    pub fn validate(&self) -> Result<(), String> {
        if !(-90.0..=90.0).contains(&self.lat) {
            return Err(format!("latitude {} is outside -90..90", self.lat));
        }
        if !(-180.0..=180.0).contains(&self.lon) {
            return Err(format!("longitude {} is outside -180..180", self.lon));
        }
        Ok(())
    }
}

/// Parameters of the geographic delay formula.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GeoSettings {
    /// Signal speed in km/s.
    pub fibre_speed: f64,
    /// Cable path length divided by great-circle distance.
    pub route_factor: f64,
}

impl Default for GeoSettings {
    fn default() -> Self {
        GeoSettings {
            fibre_speed: DEFAULT_FIBRE_SPEED_KM_S,
            route_factor: DEFAULT_ROUTE_FACTOR,
        }
    }
}

impl GeoSettings {
    /// Checks the values.
    pub fn validate(&self) -> Result<(), String> {
        if !(self.fibre_speed > 0.0 && self.fibre_speed <= 299_792.458) {
            return Err("fibre_speed must be in (0, 299792.458] km/s".into());
        }
        if !self.route_factor.is_finite() || self.route_factor < 1.0 {
            return Err("route_factor must be at least 1".into());
        }
        Ok(())
    }

    /// One-way propagation delay in ns between two points:
    /// `distance * route_factor / fibre_speed`, rounded to the nearest ns.
    pub fn delay_ns(&self, a: GeoPoint, b: GeoPoint) -> u64 {
        let km = great_circle_km(a, b);
        (km * self.route_factor / self.fibre_speed * 1e9).round() as u64
    }
}

/// Great-circle distance in km (haversine formula, spherical Earth).
pub fn great_circle_km(a: GeoPoint, b: GeoPoint) -> f64 {
    let (p1, p2) = (a.lat.to_radians(), b.lat.to_radians());
    let dp = p2 - p1;
    let dl = (b.lon - a.lon).to_radians();
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * h.sqrt().min(1.0).asin()
}

/// Built-in city table: (name, latitude, longitude), city centres rounded to
/// 0.01 degree.
pub const CITIES: &[(&str, f64, f64)] = &[
    ("Amsterdam", 52.37, 4.90),
    ("Ashburn", 39.04, -77.49),
    ("Auckland", -36.85, 174.76),
    ("Beijing", 39.90, 116.40),
    ("Buenos Aires", -34.60, -58.38),
    ("Cairo", 30.04, 31.24),
    ("Cape Town", -33.92, 18.42),
    ("Chicago", 41.88, -87.63),
    ("Dallas", 32.78, -96.80),
    ("Delhi", 28.61, 77.21),
    ("Dubai", 25.20, 55.27),
    ("Frankfurt", 50.11, 8.68),
    ("Hong Kong", 22.32, 114.17),
    ("Istanbul", 41.01, 28.98),
    ("Johannesburg", -26.20, 28.05),
    ("Lagos", 6.52, 3.38),
    ("London", 51.51, -0.13),
    ("Los Angeles", 34.05, -118.24),
    ("Madrid", 40.42, -3.70),
    ("Melbourne", -37.81, 144.96),
    ("Mexico City", 19.43, -99.13),
    ("Miami", 25.76, -80.19),
    ("Milan", 45.46, 9.19),
    ("Moscow", 55.76, 37.62),
    ("Mumbai", 19.08, 72.88),
    ("Nairobi", -1.29, 36.82),
    ("New York", 40.71, -74.01),
    ("Paris", 48.86, 2.35),
    ("San Francisco", 37.77, -122.42),
    ("Santiago", -33.45, -70.67),
    ("Sao Paulo", -23.55, -46.63),
    ("Seattle", 47.61, -122.33),
    ("Seoul", 37.57, 126.98),
    ("Shanghai", 31.23, 121.47),
    ("Singapore", 1.35, 103.82),
    ("Stockholm", 59.33, 18.07),
    ("Sydney", -33.87, 151.21),
    ("Tokyo", 35.68, 139.69),
    ("Toronto", 43.65, -79.38),
    ("Warsaw", 52.23, 21.01),
];

fn normalise(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Looks up a city by name; case, spaces, dashes and underscores are ignored.
pub fn city(name: &str) -> Option<GeoPoint> {
    let n = normalise(name);
    CITIES
        .iter()
        .find(|(c, _, _)| normalise(c) == n)
        .map(|&(_, lat, lon)| GeoPoint { lat, lon })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        let lon = city("London").unwrap();
        let nyc = city("new-york").unwrap();
        let d = great_circle_km(lon, nyc);
        // Published great-circle distance London - New York: about 5570 km.
        assert!((d - 5570.0).abs() < 15.0, "{d}");
        let tyo = city("TOKYO").unwrap();
        let lax = city("los_angeles").unwrap();
        let d = great_circle_km(tyo, lax);
        assert!((d - 8815.0).abs() < 30.0, "{d}");
        assert_eq!(great_circle_km(lon, lon), 0.0);
        // Antipodes: half the circumference.
        let a = GeoPoint { lat: 0.0, lon: 0.0 };
        let b = GeoPoint {
            lat: 0.0,
            lon: 180.0,
        };
        assert!((great_circle_km(a, b) - std::f64::consts::PI * EARTH_RADIUS_KM).abs() < 1e-6);
    }

    #[test]
    fn delay_formula() {
        let g = GeoSettings::default();
        let a = GeoPoint { lat: 0.0, lon: 0.0 };
        // 1 degree of longitude on the equator: 111.195 km.
        let b = GeoPoint { lat: 0.0, lon: 1.0 };
        let km = great_circle_km(a, b);
        assert!((km - 111.195).abs() < 0.01);
        let expected = (km * 1.3 / 204_190.0 * 1e9).round() as u64;
        assert_eq!(g.delay_ns(a, b), expected);
        // London - New York one way: about 35.5 ms with the defaults.
        let ms = g.delay_ns(city("London").unwrap(), city("New York").unwrap()) as f64 / 1e6;
        assert!((ms - 35.5).abs() < 0.5, "{ms}");
    }

    #[test]
    fn unknown_city() {
        assert!(city("Atlantis").is_none());
        assert!(
            GeoPoint {
                lat: 91.0,
                lon: 0.0
            }
            .validate()
            .is_err()
        );
    }
}
