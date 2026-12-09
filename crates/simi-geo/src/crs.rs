//! The horizontal CRSs Simi reads coordinates in, conversion between them through WGS84, and
//! naming one from a shapefile `.prj`.
//!
//! Every Korean grid here is Korea 2000 on GRS80, whose frame matches WGS84 to well under a
//! centimetre, so no datum shift applies. A `.prj` is matched exactly, by its EPSG authority or by
//! every transverse Mercator parameter; anything else is refused, never guessed.

use std::sync::LazyLock;

use crate::tm::{AREA_MARGIN_DEG, AREA_OF_USE, LonLat, Projection};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HorizontalCrs {
    /// EPSG:4326. `x` is longitude and `y` latitude, in degrees.
    Wgs84,
    /// EPSG:5179, Korea 2000 / Unified CS.
    KoreaUtmk,
    /// EPSG:5185, Korea 2000 / West Belt 2010.
    KoreaWest,
    /// EPSG:5186, Korea 2000 / Central Belt 2010.
    KoreaCentral,
    /// EPSG:5187, Korea 2000 / East Belt 2010.
    KoreaEast,
    /// EPSG:5188, Korea 2000 / East Sea Belt 2010.
    KoreaEastSea,
}

/// Latitude of origin, central meridian, scale, false easting and false northing of a grid.
type TmParameters = [f64; 5];

const GRIDS: [(HorizontalCrs, TmParameters); 5] = [
    (
        HorizontalCrs::KoreaUtmk,
        [38.0, 127.5, 0.9996, 1_000_000.0, 2_000_000.0],
    ),
    (
        HorizontalCrs::KoreaWest,
        [38.0, 125.0, 1.0, 200_000.0, 600_000.0],
    ),
    (
        HorizontalCrs::KoreaCentral,
        [38.0, 127.0, 1.0, 200_000.0, 600_000.0],
    ),
    (
        HorizontalCrs::KoreaEast,
        [38.0, 129.0, 1.0, 200_000.0, 600_000.0],
    ),
    (
        HorizontalCrs::KoreaEastSea,
        [38.0, 131.0, 1.0, 200_000.0, 600_000.0],
    ),
];

static PROJECTIONS: LazyLock<[Projection; 5]> = LazyLock::new(|| {
    GRIDS.map(|(_, [lat0, lon0, k0, fe, fn_])| Projection::new(lat0, lon0, k0, fe, fn_))
});

impl HorizontalCrs {
    pub const fn epsg(self) -> u32 {
        match self {
            Self::Wgs84 => 4326,
            Self::KoreaUtmk => 5179,
            Self::KoreaWest => 5185,
            Self::KoreaCentral => 5186,
            Self::KoreaEast => 5187,
            Self::KoreaEastSea => 5188,
        }
    }

    pub fn from_epsg(code: u32) -> Option<Self> {
        [
            Self::Wgs84,
            Self::KoreaUtmk,
            Self::KoreaWest,
            Self::KoreaCentral,
            Self::KoreaEast,
            Self::KoreaEastSea,
        ]
        .into_iter()
        .find(|crs| crs.epsg() == code)
    }

    fn projection(self) -> Option<&'static Projection> {
        let index = GRIDS.iter().position(|(crs, _)| *crs == self)?;
        Some(&PROJECTIONS[index])
    }

    /// The WGS84 position of `(x, y)`, or `None` when it is not a position in this CRS: not
    /// finite, off the globe, or for a Korean grid outside Korea's area of use.
    pub fn to_wgs84(self, x: f64, y: f64) -> Option<LonLat> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let Some(projection) = self.projection() else {
            return ((-180.0..=180.0).contains(&x) && (-90.0..=90.0).contains(&y))
                .then_some(LonLat { lon: x, lat: y });
        };
        let p = projection.inverse(x, y);
        let [west, south, east, north] = AREA_OF_USE;
        let m = AREA_MARGIN_DEG;
        ((west - m..=east + m).contains(&p.lon) && (south - m..=north + m).contains(&p.lat))
            .then_some(p)
    }

    /// `(x, y)` of a WGS84 position. Valid for a Korean grid only inside Korea.
    pub fn from_wgs84(self, p: LonLat) -> (f64, f64) {
        match self.projection() {
            Some(projection) => projection.forward(p),
            None => (p.lon, p.lat),
        }
    }

    /// The CRS a shapefile `.prj` (WKT 1, or WKT 2 with an EPSG id) names.
    pub fn from_prj(text: &str) -> Result<Self, PrjError> {
        let root = wkt::parse(text).ok_or(PrjError::Unreadable)?;
        let wkt::Wkt::Node(key, args) = &root else {
            return Err(PrjError::Unreadable);
        };
        let unsupported = || PrjError::Unsupported {
            name: wkt::first_text(args).unwrap_or(key).to_owned(),
        };
        if let Some(code) = wkt::epsg_authority(args) {
            return Self::from_epsg(code).ok_or_else(unsupported);
        }
        match key.as_str() {
            "GEOGCS" if geographic_datum(args) == Some(Datum::Wgs84) => Ok(Self::Wgs84),
            "PROJCS" => projected(args).ok_or_else(unsupported),
            _ => Err(unsupported()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrjError {
    /// Not WKT this reader can parse.
    Unreadable,
    /// WKT for a CRS outside [`HorizontalCrs`], or one it cannot pin down exactly.
    Unsupported { name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Datum {
    Wgs84,
    Korea2000,
}

const WGS84_INVERSE_FLATTENING: f64 = 298.257_223_563;
const GRS80_INVERSE_FLATTENING: f64 = 298.257_222_101;
const SEMI_MAJOR_M: f64 = 6_378_137.0;
const DEGREE_RAD: f64 = 0.017_453_292_519_943_3;

fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * b.abs().max(1.0)
}

fn normalized(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The datum of a `GEOGCS` node's arguments, when its name, ellipsoid, prime meridian and angle
/// unit all agree on one.
fn geographic_datum(args: &[wkt::Wkt]) -> Option<Datum> {
    let datum = wkt::child(args, "DATUM")?;
    let spheroid = wkt::child(datum, "SPHEROID")?;
    let (a, inverse_f) = (wkt::number(spheroid, 1)?, wkt::number(spheroid, 2)?);
    let name = normalized(wkt::first_text(datum)?);
    let found = match name.as_str() {
        "dwgs1984" | "wgs1984" | "worldgeodeticsystem1984" => {
            same(inverse_f, WGS84_INVERSE_FLATTENING).then_some(Datum::Wgs84)
        }
        "dkorea2000" | "korea2000" | "geocentricdatumofkorea" => {
            same(inverse_f, GRS80_INVERSE_FLATTENING).then_some(Datum::Korea2000)
        }
        _ => None,
    }?;
    let greenwich = wkt::child(args, "PRIMEM").and_then(|primem| wkt::number(primem, 1));
    let degrees = wkt::child(args, "UNIT").and_then(|unit| wkt::number(unit, 1));
    (same(a, SEMI_MAJOR_M)
        && greenwich.is_some_and(|lon| lon == 0.0)
        && degrees.is_some_and(|rad| same(rad, DEGREE_RAD)))
    .then_some(found)
}

fn projected(args: &[wkt::Wkt]) -> Option<HorizontalCrs> {
    if geographic_datum(wkt::child(args, "GEOGCS")?)? != Datum::Korea2000 {
        return None;
    }
    let projection = wkt::first_text(wkt::child(args, "PROJECTION")?)?;
    let metres = wkt::child(args, "UNIT").and_then(|unit| wkt::number(unit, 1));
    if normalized(projection) != "transversemercator" || !metres.is_some_and(|m| same(m, 1.0)) {
        return None;
    }
    let parameter = |name: &str| {
        let mut values = args.iter().filter_map(|arg| match arg {
            wkt::Wkt::Node(key, params)
                if key == "PARAMETER"
                    && wkt::first_text(params).is_some_and(|n| normalized(n) == name) =>
            {
                wkt::number(params, 1)
            }
            _ => None,
        });
        match (values.next(), values.next()) {
            (Some(value), None) => Some(value),
            _ => None,
        }
    };
    let given = [
        parameter("latitudeoforigin")?,
        parameter("centralmeridian")?,
        parameter("scalefactor")?,
        parameter("falseeasting")?,
        parameter("falsenorthing")?,
    ];
    let known = [
        "latitudeoforigin",
        "centralmeridian",
        "scalefactor",
        "falseeasting",
        "falsenorthing",
    ];
    let extra = args.iter().any(|arg| {
        matches!(arg, wkt::Wkt::Node(key, params) if key == "PARAMETER"
            && !wkt::first_text(params).is_some_and(|n| known.contains(&normalized(n).as_str())))
    });
    if extra {
        return None;
    }
    GRIDS
        .iter()
        .find(|(_, grid)| grid.iter().zip(given).all(|(&want, got)| same(got, want)))
        .map(|(crs, _)| *crs)
}

/// Just enough of WKT to read a `.prj`: nested `KEYWORD[...]` nodes of quoted text and numbers.
mod wkt {
    /// The deepest nesting accepted. Real `.prj` files nest four or five levels.
    const MAX_DEPTH: usize = 16;
    /// A `.prj` is a few hundred bytes.
    const MAX_BYTES: usize = 64 * 1024;

    #[derive(Debug, Clone, PartialEq)]
    pub enum Wkt {
        /// An upper-cased keyword and its arguments; a bare word such as `EAST` has none.
        Node(String, Vec<Wkt>),
        Text(String),
        Number(f64),
    }

    pub fn parse(text: &str) -> Option<Wkt> {
        if text.len() > MAX_BYTES {
            return None;
        }
        let mut parser = Parser {
            rest: text.trim_start_matches('\u{feff}'),
        };
        let root = parser.node(0)?;
        parser.skip_space();
        parser.rest.is_empty().then_some(root)
    }

    pub fn first_text(args: &[Wkt]) -> Option<&str> {
        match args.first()? {
            Wkt::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The arguments of the only child node named `key`.
    pub fn child<'a>(args: &'a [Wkt], key: &str) -> Option<&'a [Wkt]> {
        let mut found = args.iter().filter_map(|arg| match arg {
            Wkt::Node(k, children) if k == key => Some(children.as_slice()),
            _ => None,
        });
        match (found.next(), found.next()) {
            (Some(children), None) => Some(children),
            _ => None,
        }
    }

    pub fn number(args: &[Wkt], index: usize) -> Option<f64> {
        match args.get(index)? {
            Wkt::Number(value) => Some(*value),
            _ => None,
        }
    }

    /// The code of a direct `AUTHORITY["EPSG","5186"]` or `ID["EPSG",5186]` child.
    pub fn epsg_authority(args: &[Wkt]) -> Option<u32> {
        let node = child(args, "AUTHORITY").or_else(|| child(args, "ID"))?;
        if !first_text(node)?.eq_ignore_ascii_case("EPSG") {
            return None;
        }
        match node.get(1)? {
            Wkt::Text(code) => code.trim().parse().ok(),
            Wkt::Number(code)
                if code.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(code) =>
            {
                Some(*code as u32)
            }
            _ => None,
        }
    }

    struct Parser<'a> {
        rest: &'a str,
    }

    impl Parser<'_> {
        fn skip_space(&mut self) {
            self.rest = self.rest.trim_start();
        }

        fn eat(&mut self, c: char) -> bool {
            self.skip_space();
            match self.rest.strip_prefix(c) {
                Some(rest) => {
                    self.rest = rest;
                    true
                }
                None => false,
            }
        }

        fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &str {
            let end = self.rest.find(|c| !keep(c)).unwrap_or(self.rest.len());
            let (taken, rest) = self.rest.split_at(end);
            self.rest = rest;
            taken
        }

        fn node(&mut self, depth: usize) -> Option<Wkt> {
            if depth > MAX_DEPTH {
                return None;
            }
            self.skip_space();
            let key = self
                .take_while(|c| c.is_ascii_alphanumeric() || c == '_')
                .to_ascii_uppercase();
            if key.is_empty() {
                return None;
            }
            let close = if self.eat('[') {
                ']'
            } else if self.eat('(') {
                ')'
            } else {
                return Some(Wkt::Node(key, Vec::new()));
            };
            let mut args = Vec::new();
            loop {
                args.push(self.value(depth + 1)?);
                if self.eat(close) {
                    return Some(Wkt::Node(key, args));
                }
                if !self.eat(',') {
                    return None;
                }
            }
        }

        fn value(&mut self, depth: usize) -> Option<Wkt> {
            self.skip_space();
            let first = self.rest.chars().next()?;
            if first == '"' {
                self.rest = &self.rest[1..];
                let mut text = String::new();
                loop {
                    let end = self.rest.find('"')?;
                    text.push_str(&self.rest[..end]);
                    self.rest = &self.rest[end + 1..];
                    match self.rest.strip_prefix('"') {
                        Some(rest) => {
                            text.push('"');
                            self.rest = rest;
                        }
                        None => return Some(Wkt::Text(text)),
                    }
                }
            }
            if first.is_ascii_digit() || matches!(first, '-' | '+' | '.') {
                let number = self.take_while(|c| c.is_ascii_digit() || "+-.eE".contains(c));
                return number
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(Wkt::Number);
            }
            self.node(depth)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRJ_5186: &str = r#"PROJCS["Korea_2000_Korea_Central_Belt_2010",GEOGCS["GCS_Korea_2000",DATUM["D_Korea_2000",SPHEROID["GRS_1980",6378137.0,298.257222101]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",200000.0],PARAMETER["False_Northing",600000.0],PARAMETER["Central_Meridian",127.0],PARAMETER["Scale_Factor",1.0],PARAMETER["Latitude_Of_Origin",38.0],UNIT["Meter",1.0]]"#;

    #[derive(serde::Deserialize)]
    struct Vector {
        lon: f64,
        lat: f64,
        x: f64,
        y: f64,
    }

    #[test]
    fn every_korean_grid_matches_pyproj_to_a_millimetre() {
        let vectors: std::collections::BTreeMap<u32, Vec<Vector>> =
            serde_json::from_str(include_str!("../tests/fixtures/crs_pyproj.json")).unwrap();
        assert_eq!(vectors.len(), 5);
        for (epsg, points) in vectors {
            let crs = HorizontalCrs::from_epsg(epsg).unwrap();
            for v in points {
                let (x, y) = crs.from_wgs84(LonLat {
                    lon: v.lon,
                    lat: v.lat,
                });
                assert!(
                    (x - v.x).abs() < 1e-3 && (y - v.y).abs() < 1e-3,
                    "{epsg} {x} {y}"
                );
                let back = crs.to_wgs84(v.x, v.y).unwrap();
                assert!((back.lon - v.lon).abs() < 1e-8, "{epsg} {back:?}");
                assert!((back.lat - v.lat).abs() < 1e-8, "{epsg} {back:?}");
            }
        }
    }

    #[test]
    fn a_grid_coordinate_far_from_korea_is_not_a_position() {
        assert_eq!(
            HorizontalCrs::KoreaCentral.to_wgs84(-2_000_000.0, 0.0),
            None
        );
        assert_eq!(
            HorizontalCrs::KoreaCentral.to_wgs84(f64::NAN, 600_000.0),
            None
        );
        assert_eq!(HorizontalCrs::Wgs84.to_wgs84(181.0, 0.0), None);
        assert!(HorizontalCrs::Wgs84.to_wgs84(-0.13, 51.5).is_some());
    }

    #[test]
    fn an_esri_prj_is_matched_by_its_parameters() {
        assert_eq!(
            HorizontalCrs::from_prj(PRJ_5186),
            Ok(HorizontalCrs::KoreaCentral)
        );
        let east = PRJ_5186.replace("127.0]", "129.0]");
        assert_eq!(HorizontalCrs::from_prj(&east), Ok(HorizontalCrs::KoreaEast));
        let wgs = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        assert_eq!(HorizontalCrs::from_prj(wgs), Ok(HorizontalCrs::Wgs84));
    }

    #[test]
    fn an_epsg_authority_names_the_crs() {
        let with_authority = format!(
            "{},AUTHORITY[\"EPSG\",\"5187\"]]",
            PRJ_5186.strip_suffix(']').unwrap()
        );
        assert_eq!(
            HorizontalCrs::from_prj(&with_authority),
            Ok(HorizontalCrs::KoreaEast)
        );
        let wkt2 = r#"PROJCRS["Korea 2000 / Unified CS",BASEGEOGCRS["Korea 2000",DATUM["Geocentric datum of Korea",ELLIPSOID["GRS 1980",6378137,298.257222101]]],CONVERSION["Korea Unified Belt",METHOD["Transverse Mercator"]],ID["EPSG",5179]]"#;
        assert_eq!(HorizontalCrs::from_prj(wkt2), Ok(HorizontalCrs::KoreaUtmk));
    }

    #[test]
    fn a_crs_that_is_not_exactly_known_is_refused() {
        let old_belt = PRJ_5186.replace("600000.0", "500000.0");
        let bessel = PRJ_5186
            .replace("D_Korea_2000", "D_Korean_Datum_1985")
            .replace("6378137.0,298.257222101", "6377397.155,299.1528128");
        let geographic_korea = r#"GEOGCS["GCS_Korea_2000",DATUM["D_Korea_2000",SPHEROID["GRS_1980",6378137.0,298.257222101]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        let feet = PRJ_5186.replace(
            "UNIT[\"Meter\",1.0]",
            "UNIT[\"Foot_US\",0.3048006096012192]",
        );
        let utm52 = PRJ_5186
            .replace(
                "Korea_2000_Korea_Central_Belt_2010",
                "WGS_1984_UTM_Zone_52N",
            )
            .replace("200000.0", "500000.0")
            .replace("600000.0", "0.0")
            .replace("127.0]", "129.0]")
            .replace("1.0],PARAMETER[\"Latitude", "0.9996],PARAMETER[\"Latitude")
            .replace("38.0]", "0.0]");
        for prj in [&old_belt, &bessel, geographic_korea, &feet, &utm52] {
            assert!(
                matches!(
                    HorizontalCrs::from_prj(prj),
                    Err(PrjError::Unsupported { .. })
                ),
                "{prj}"
            );
        }
        let authority = format!(
            "{},AUTHORITY[\"EPSG\",\"5174\"]]",
            PRJ_5186.strip_suffix(']').unwrap()
        );
        assert_eq!(
            HorizontalCrs::from_prj(&authority),
            Err(PrjError::Unsupported {
                name: "Korea_2000_Korea_Central_Belt_2010".to_owned()
            })
        );
        assert_eq!(
            HorizontalCrs::from_prj("PROJCS[\"x\""),
            Err(PrjError::Unreadable)
        );
        let deep = format!("{}1{}", "A[".repeat(100), "]".repeat(100));
        assert_eq!(HorizontalCrs::from_prj(&deep), Err(PrjError::Unreadable));
    }
}
