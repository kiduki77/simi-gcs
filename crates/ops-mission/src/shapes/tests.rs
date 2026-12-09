use std::io::{Cursor, Read, Write};

use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use serde::Deserialize;
use simi_geo::crs::HorizontalCrs;
use zip::write::SimpleFileOptions;

use super::*;

const KML: &[u8] = include_bytes!("../../tests/fixtures/shapes/shapes.kml");
const KMZ: &[u8] = include_bytes!("../../tests/fixtures/shapes/shapes.kmz");
const GEOJSON: &[u8] = include_bytes!("../../tests/fixtures/shapes/shapes.geojson");
const SHP_5186: &[u8] = include_bytes!("../../tests/fixtures/shapes/shapes_5186.zip");
const DXF_5179: &[u8] = include_bytes!("../../tests/fixtures/shapes/shapes_5179.dxf");

#[derive(Deserialize)]
struct Expected {
    shapes: Vec<ExpectedShape>,
    dropped_z: BTreeMap<String, bool>,
    crs: BTreeMap<String, u32>,
    shp_5186_pyproj: Vec<Vec<[f64; 2]>>,
}

#[derive(Deserialize)]
struct ExpectedShape {
    name: String,
    kind: String,
    /// `[lat, lon]`.
    points: Vec<[f64; 2]>,
}

fn expected() -> Expected {
    serde_json::from_str(include_str!("../../tests/fixtures/shapes/expected.json")).unwrap()
}

/// Ground distance in metres, near enough for a centimetre check over a few kilometres.
fn metres(point: &PlanPoint, [lat, lon]: [f64; 2]) -> f64 {
    let north = (point.lat_deg - lat) * 111_320.0;
    let east = (point.lon_deg - lon) * 111_320.0 * lat.to_radians().cos();
    north.hypot(east)
}

fn assert_within_cm(shape: &ImportedShape, points: &[[f64; 2]], what: &str) {
    assert_eq!(shape.points.len(), points.len(), "{what}");
    for (got, want) in shape.points.iter().zip(points) {
        let off = metres(got, *want);
        assert!(off < 0.01, "{what}: {got:?} is {off} m from {want:?}");
    }
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

#[test]
fn each_format_reads_fixture() {
    let expected = expected();
    let cases: [(&str, ShapeFormat, &[u8], Option<HorizontalCrs>); 5] = [
        ("shapes.kml", ShapeFormat::Kml, KML, None),
        ("shapes.kmz", ShapeFormat::Kmz, KMZ, None),
        ("shapes.geojson", ShapeFormat::GeoJson, GEOJSON, None),
        ("shapes_5186.zip", ShapeFormat::ShapefileZip, SHP_5186, None),
        (
            "shapes_5179.dxf",
            ShapeFormat::Dxf,
            DXF_5179,
            Some(HorizontalCrs::KoreaUtmk),
        ),
    ];
    for (file, format, bytes, crs) in cases {
        assert_eq!(ShapeFormat::from_filename(file), Some(format));
        let read = import(format, bytes, crs).unwrap_or_else(|e| panic!("{file}: {e:?}"));
        assert_eq!(read.crs, expected.crs[file], "{file}");
        assert_eq!(read.dropped_z, expected.dropped_z[file], "{file}");
        assert_eq!(read.shapes.len(), expected.shapes.len(), "{file}");
        for (shape, want) in read.shapes.iter().zip(&expected.shapes) {
            assert_eq!(shape.name.as_deref(), Some(want.name.as_str()), "{file}");
            assert_eq!(
                serde_json::to_value(shape.kind).unwrap(),
                want.kind.as_str(),
                "{file}"
            );
            assert_within_cm(shape, &want.points, file);
        }
    }
}

#[test]
fn shp_prj_5186_matches_pyproj() {
    let read = import(ShapeFormat::ShapefileZip, SHP_5186, None).unwrap();
    assert_eq!(read.crs, 5186);
    let pyproj = expected().shp_5186_pyproj;
    assert_eq!(read.shapes.len(), pyproj.len());
    for (shape, points) in read.shapes.iter().zip(&pyproj) {
        assert_within_cm(shape, points, "shp 5186");
    }
    assert_eq!(read.shapes[0].properties["KIND"], "polygon");
}

#[test]
fn a_shapefile_without_prj_takes_the_requested_crs() {
    let mut archive = zip::ZipArchive::new(Cursor::new(SHP_5186)).unwrap();
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        if !name.ends_with(".prj") {
            entries.push((name, bytes));
        }
    }
    let entries: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let no_prj = zip_of(&entries);
    assert_eq!(
        import(ShapeFormat::ShapefileZip, &no_prj, None),
        Err(ImportRefusal::CrsRequired)
    );
    let read = import(
        ShapeFormat::ShapefileZip,
        &no_prj,
        Some(HorizontalCrs::KoreaCentral),
    )
    .unwrap();
    assert_within_cm(&read.shapes[2], &expected().shapes[2].points, "no prj");
}

#[test]
fn dxf_without_crs_refused() {
    assert_eq!(
        import(ShapeFormat::Dxf, DXF_5179, None),
        Err(ImportRefusal::CrsRequired)
    );
}

#[test]
fn the_requested_crs_is_one_of_the_supported_epsg_codes() {
    assert_eq!(parse_crs(" EPSG:5186 "), Ok(HorizontalCrs::KoreaCentral));
    assert_eq!(parse_crs("epsg:4326"), Ok(HorizontalCrs::Wgs84));
    assert_eq!(parse_crs("5188"), Ok(HorizontalCrs::KoreaEastSea));
    for unknown in ["5174", "EPSG:32652", "korea", ""] {
        assert_eq!(
            parse_crs(unknown),
            Err(ImportRefusal::CrsUnsupported {
                crs: unknown.trim().to_owned()
            })
        );
    }
}

#[test]
fn kmz_zip_bomb_stops_at_limit() {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file("doc.kml", SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"<kml>").unwrap();
    let padding = vec![b' '; 1024 * 1024];
    for _ in 0..101 {
        writer.write_all(&padding).unwrap();
    }
    writer.write_all(b"</kml>").unwrap();
    let bomb = writer.finish().unwrap().into_inner();
    assert!((bomb.len() as u64) < limits::MAX_FILE_BYTES);
    assert_eq!(
        import(ShapeFormat::Kmz, &bomb, None),
        Err(ImportRefusal::ArchiveTooLarge)
    );
}

#[test]
fn archives_that_escape_or_hold_too_many_entries_are_refused() {
    let doc =
        br#"<kml><Placemark><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    assert!(import(ShapeFormat::Kmz, &zip_of(&[("doc.kml", doc)]), None).is_ok());
    assert_eq!(
        import(ShapeFormat::Kmz, &zip_of(&[("../doc.kml", doc)]), None),
        Err(ImportRefusal::InvalidFile)
    );
    let names: Vec<String> = (0..=limits::MAX_ENTRIES)
        .map(|i| format!("{i}.kml"))
        .collect();
    let many: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &doc[..])).collect();
    assert_eq!(
        import(ShapeFormat::Kmz, &zip_of(&many), None),
        Err(ImportRefusal::TooManyEntries)
    );
}

#[test]
fn kml_with_a_document_type_or_an_unknown_entity_is_refused() {
    let laughs = br#"<?xml version="1.0"?>
<!DOCTYPE kml [<!ENTITY a "aaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;">]>
<kml><Placemark><name>&b;</name><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    let external = br#"<?xml version="1.0"?>
<!DOCTYPE kml [<!ENTITY x SYSTEM "file:///etc/passwd">]>
<kml><Placemark><name>&x;</name><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    let undeclared =
        br#"<kml><Placemark><name>&x;</name><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    let plain_doctype = br#"<!DOCTYPE kml><kml><Placemark><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    for kml in [
        &laughs[..],
        &external[..],
        &undeclared[..],
        &plain_doctype[..],
    ] {
        assert_eq!(
            import(ShapeFormat::Kml, kml, None),
            Err(ImportRefusal::InvalidFile)
        );
    }
    let escaped = br#"<kml><Placemark><name>A &amp; B &#xAC00;</name><Point><coordinates>127,37</coordinates></Point></Placemark></kml>"#;
    let read = import(ShapeFormat::Kml, escaped, None).unwrap();
    assert_eq!(read.shapes[0].name.as_deref(), Some("A & B 가"));
}

#[test]
fn too_many_vertices_refused() {
    let line = |n: usize| {
        let points: Vec<[f64; 2]> = (0..n).map(|i| [127.0 + i as f64 * 1e-6, 37.0]).collect();
        serde_json::json!({
            "type": "Feature", "properties": {},
            "geometry": { "type": "LineString", "coordinates": points },
        })
    };
    let collection = |n: usize| {
        serde_json::json!({ "type": "FeatureCollection", "features": [line(2), line(n)] })
            .to_string()
    };
    let at_limit = import(
        ShapeFormat::GeoJson,
        collection(limits::MAX_VERTICES).as_bytes(),
        None,
    )
    .unwrap();
    assert_eq!(at_limit.shapes[1].points.len(), limits::MAX_VERTICES);
    assert_eq!(
        import(
            ShapeFormat::GeoJson,
            collection(limits::MAX_VERTICES + 1).as_bytes(),
            None
        ),
        Err(ImportRefusal::TooManyVertices { index: 1 })
    );
}

#[test]
fn too_many_features_refused() {
    let points: Vec<[f64; 2]> = (0..=limits::MAX_FEATURES)
        .map(|i| [127.0 + i as f64 * 1e-5, 37.0])
        .collect();
    let many = serde_json::json!({ "type": "MultiPoint", "coordinates": points }).to_string();
    assert_eq!(
        import(ShapeFormat::GeoJson, many.as_bytes(), None),
        Err(ImportRefusal::TooManyFeatures)
    );
}

#[test]
fn broken_shapes_are_refused_by_their_index() {
    let feature = |geometry: serde_json::Value| serde_json::json!({ "type": "Feature", "properties": null, "geometry": geometry });
    let good = feature(serde_json::json!({ "type": "Point", "coordinates": [127.0, 37.0] }));
    let cases = [
        serde_json::json!({ "type": "Polygon", "coordinates": [
            [[127.0, 37.0], [127.1, 37.0], [127.1, 37.1], [127.0, 37.0]],
            [[127.02, 37.01], [127.05, 37.01], [127.05, 37.02], [127.02, 37.01]],
        ]}),
        serde_json::json!({ "type": "Polygon", "coordinates": [
            [[127.0, 37.0], [127.1, 37.1], [127.2, 37.2], [127.0, 37.0]],
        ]}),
        serde_json::json!({ "type": "LineString", "coordinates": [[127.0, 37.0]] }),
        serde_json::json!({ "type": "Point", "coordinates": [127.0, 91.0] }),
    ];
    for geometry in cases {
        let file = serde_json::json!({
            "type": "FeatureCollection", "features": [good.clone(), feature(geometry.clone())],
        })
        .to_string();
        assert_eq!(
            import(ShapeFormat::GeoJson, file.as_bytes(), None),
            Err(ImportRefusal::InvalidGeometry { index: 1 }),
            "{geometry}"
        );
    }
}

#[test]
fn a_geojson_crs_member_is_followed_or_refused() {
    let file = |name: &str| {
        serde_json::json!({
            "type": "Point", "coordinates": [234_000.0, 418_000.0],
            "crs": { "type": "name", "properties": { "name": name } },
        })
        .to_string()
    };
    let read = import(
        ShapeFormat::GeoJson,
        file("urn:ogc:def:crs:EPSG::5186").as_bytes(),
        None,
    )
    .unwrap();
    assert_eq!(read.crs, 5186);
    assert_eq!(
        import(
            ShapeFormat::GeoJson,
            file("urn:ogc:def:crs:EPSG::2097").as_bytes(),
            None
        ),
        Err(ImportRefusal::CrsUnsupported {
            crs: "urn:ogc:def:crs:EPSG::2097".to_owned()
        })
    );
}

fn multipart(filename: &str, file: &[u8], crs: Option<&str>) -> (HeaderMap, Body) {
    let mut body = Vec::new();
    body.extend(
        format!(
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(file);
    if let Some(crs) = crs {
        body.extend(
            format!("\r\n--b\r\nContent-Disposition: form-data; name=\"crs\"\r\n\r\n{crs}")
                .as_bytes(),
        );
    }
    body.extend(b"\r\n--b--\r\n");
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        "multipart/form-data; boundary=b".parse().unwrap(),
    );
    (headers, Body::from(body))
}

async fn post(headers: HeaderMap, body: Body) -> (u16, serde_json::Value) {
    let response = http::import_shapes(headers, body).await.into_response();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn the_route_reads_a_form_and_answers_refusals_as_codes() {
    let (headers, body) = multipart("site.dxf", DXF_5179, Some("EPSG:5179"));
    let (status, reply) = post(headers, body).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["crs"], 5179);
    assert_eq!(reply["shapes"][0]["kind"], "polygon");

    let (headers, body) = multipart("site.dxf", DXF_5179, None);
    let (status, reply) = post(headers, body).await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (422, Some("crs_required"))
    );

    let (headers, body) = multipart("site.dxf", DXF_5179, Some("5174"));
    let (status, reply) = post(headers, body).await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (422, Some("crs_unsupported"))
    );
    assert_eq!(reply["params"]["crs"], "5174");

    let (headers, body) = multipart("site.dwg", DXF_5179, None);
    let (_, reply) = post(headers, body).await;
    assert_eq!(reply["code"], "unsupported_format");

    let (headers, body) = multipart("big.kml", &vec![b' '; 20 * 1024 * 1024 + 1], None);
    let (status, reply) = post(headers, body).await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (413, Some("file_too_large"))
    );
}

/// A `.shp` of the given record contents, numbered from 1.
fn shp_of(shape_type: i32, contents: &[Vec<u8>]) -> Vec<u8> {
    let mut file = vec![0u8; 100];
    file[..4].copy_from_slice(&9994i32.to_be_bytes());
    file[28..32].copy_from_slice(&1000i32.to_le_bytes());
    file[32..36].copy_from_slice(&shape_type.to_le_bytes());
    for (number, content) in contents.iter().enumerate() {
        file.extend((number as i32 + 1).to_be_bytes());
        file.extend((content.len() as i32 / 2).to_be_bytes());
        file.extend(content);
    }
    let words = (file.len() / 2) as i32;
    file[24..28].copy_from_slice(&words.to_be_bytes());
    file
}

fn point_record(x: f64, y: f64) -> Vec<u8> {
    let mut content = 1i32.to_le_bytes().to_vec();
    content.extend(x.to_le_bytes());
    content.extend(y.to_le_bytes());
    content
}

fn multipoint_record(points: &[[f64; 2]]) -> Vec<u8> {
    let mut content = 8i32.to_le_bytes().to_vec();
    content.extend([0u8; 32]);
    content.extend((points.len() as i32).to_le_bytes());
    for [x, y] in points {
        content.extend(x.to_le_bytes());
        content.extend(y.to_le_bytes());
    }
    content
}

/// A dBASE table of `rows` rows whose every field is `width` copies of `fill`.
fn dbf_of(fields: &[String], width: u8, rows: usize, fill: u8) -> Vec<u8> {
    let header = 32 + 32 * fields.len() + 1;
    let row_bytes = 1 + fields.len() * usize::from(width);
    let mut dbf = vec![3, 126, 1, 1];
    dbf.extend((rows as u32).to_le_bytes());
    dbf.extend((header as u16).to_le_bytes());
    dbf.extend((row_bytes as u16).to_le_bytes());
    dbf.extend([0; 20]);
    for name in fields {
        let mut descriptor = [0u8; 32];
        descriptor[..name.len()].copy_from_slice(name.as_bytes());
        descriptor[11] = b'C';
        descriptor[16] = width;
        dbf.extend(descriptor);
    }
    dbf.push(0x0d);
    for _ in 0..rows {
        dbf.push(b' ');
        dbf.extend(std::iter::repeat_n(fill, row_bytes - 1));
    }
    dbf
}

fn shapefile(shp: &[u8], dbf: &[u8]) -> Vec<u8> {
    zip_of(&[("a.shp", shp), ("a.dbf", dbf)])
}

#[test]
fn a_dbf_with_more_rows_than_the_feature_limit_is_refused() {
    let shp = shp_of(1, &[point_record(127.0, 37.0)]);
    let at_limit = shapefile(&shp, &dbf_of(&[], 0, limits::MAX_FEATURES, b' '));
    let read = import(
        ShapeFormat::ShapefileZip,
        &at_limit,
        Some(HorizontalCrs::Wgs84),
    )
    .unwrap();
    assert_eq!(read.shapes.len(), 1);
    let over = shapefile(&shp, &dbf_of(&[], 0, limits::MAX_FEATURES + 1, b' '));
    assert_eq!(
        import(ShapeFormat::ShapefileZip, &over, Some(HorizontalCrs::Wgs84)),
        Err(ImportRefusal::TooManyFeatures)
    );
}

#[test]
fn a_dbf_header_longer_than_the_file_is_refused() {
    let mut dbf = vec![3, 126, 1, 1];
    dbf.extend(0u32.to_le_bytes());
    dbf.extend(1000u16.to_le_bytes());
    dbf.extend(1u16.to_le_bytes());
    dbf.extend([0; 20]);
    dbf.extend(b"AB");
    assert_eq!(dbf.len(), 34);
    let shp = shp_of(1, &[point_record(127.0, 37.0)]);
    assert_eq!(
        import(
            ShapeFormat::ShapefileZip,
            &shapefile(&shp, &dbf),
            Some(HorizontalCrs::Wgs84)
        ),
        Err(ImportRefusal::InvalidFile)
    );
}

fn points_near(n: usize) -> Vec<[f64; 2]> {
    (0..n).map(|i| [127.0 + i as f64 * 1e-6, 37.0]).collect()
}

/// Either the import is refused for its size, or its JSON fits the response limit.
fn assert_result_bounded(read: Result<ShapeImport, ImportRefusal>, what: &str) -> bool {
    match read {
        Err(ImportRefusal::ResultTooLarge) => false,
        Ok(read) => {
            let json = serde_json::to_vec(&read).unwrap();
            assert!(
                json.len() as u64 <= limits::MAX_RESULT_BYTES,
                "{what}: {} bytes of JSON",
                json.len()
            );
            true
        }
        Err(other) => panic!("{what}: {other:?}"),
    }
}

#[test]
fn attributes_repeated_over_many_parts_are_held_to_the_result_limit() {
    let parts = 1000;
    let value = "v".repeat(64 * 1024);

    let geometries: String = points_near(parts)
        .iter()
        .map(|[x, y]| format!("<Point><coordinates>{x},{y}</coordinates></Point>"))
        .collect();
    let kml = format!(
        "<kml><Placemark><ExtendedData><Data name=\"k\"><value>{value}</value></Data>\
         </ExtendedData><MultiGeometry>{geometries}</MultiGeometry></Placemark></kml>"
    );
    assert!(!assert_result_bounded(
        import(ShapeFormat::Kml, kml.as_bytes(), None),
        "kml"
    ));

    let geojson = serde_json::json!({
        "type": "Feature", "properties": { "k": value },
        "geometry": { "type": "MultiPoint", "coordinates": points_near(parts) },
    })
    .to_string();
    assert!(!assert_result_bounded(
        import(ShapeFormat::GeoJson, geojson.as_bytes(), None),
        "geojson"
    ));

    let fields: Vec<String> = (0..256).map(|i| format!("F{i}")).collect();
    let shp = shp_of(8, &[multipoint_record(&points_near(parts))]);
    let zip = shapefile(&shp, &dbf_of(&fields, 255, 1, b'v'));
    assert!(!assert_result_bounded(
        import(ShapeFormat::ShapefileZip, &zip, Some(HorizontalCrs::Wgs84)),
        "shp"
    ));
}

#[test]
fn the_result_limit_counts_escaped_json() {
    let control = "\u{1}".repeat(1024 * 1024);
    let file = |parts: usize| {
        serde_json::json!({
            "type": "Feature", "properties": { "k": control },
            "geometry": { "type": "MultiPoint", "coordinates": points_near(parts) },
        })
        .to_string()
    };
    assert!(assert_result_bounded(
        import(ShapeFormat::GeoJson, file(4).as_bytes(), None),
        "4 parts"
    ));
    assert!(!assert_result_bounded(
        import(ShapeFormat::GeoJson, file(6).as_bytes(), None),
        "6 parts"
    ));
}

#[test]
fn kml_nested_past_the_depth_limit_is_refused() {
    let nested = |depth: usize| {
        format!(
            "<kml>{}{}</kml>",
            "<a>".repeat(depth - 1),
            "</a>".repeat(depth - 1)
        )
    };
    assert!(
        import(
            ShapeFormat::Kml,
            nested(limits::MAX_XML_DEPTH).as_bytes(),
            None
        )
        .is_ok()
    );
    assert_eq!(
        import(
            ShapeFormat::Kml,
            nested(limits::MAX_XML_DEPTH + 1).as_bytes(),
            None
        ),
        Err(ImportRefusal::InvalidFile)
    );
}

#[test]
fn a_kml_tuple_with_an_empty_value_is_invalid() {
    for coordinates in [",127,37", "127,,37", "127,37,"] {
        let kml = format!(
            "<kml><Placemark><Point><coordinates>{coordinates}</coordinates></Point></Placemark></kml>"
        );
        assert_eq!(
            import(ShapeFormat::Kml, kml.as_bytes(), None),
            Err(ImportRefusal::InvalidGeometry { index: 0 }),
            "{coordinates}"
        );
    }
}

fn entries_of(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    (0..archive.len())
        .map(|index| {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

fn prefixes(bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    (0..bytes.len()).map(|end| bytes[..end].to_vec())
}

/// Every prefix of `bytes`, and `bytes` with each byte set to 0x7f and to 0xff.
fn damaged(bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    let mutations = (0..bytes.len()).flat_map(move |at| {
        [0x7f, 0xff].into_iter().map(move |value| {
            let mut copy = bytes.to_vec();
            copy[at] = value;
            copy
        })
    });
    prefixes(bytes).chain(mutations)
}

fn stored_zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

#[test]
fn truncated_or_damaged_files_never_panic() {
    let crs = Some(HorizontalCrs::KoreaUtmk);
    for (format, bytes) in [
        (ShapeFormat::Kml, KML),
        (ShapeFormat::GeoJson, GEOJSON),
        (ShapeFormat::Dxf, DXF_5179),
    ] {
        for variant in damaged(bytes) {
            let _ = import(format, &variant, crs);
        }
    }
    for (format, archive) in [
        (ShapeFormat::Kmz, KMZ),
        (ShapeFormat::ShapefileZip, SHP_5186),
    ] {
        for variant in prefixes(archive) {
            let _ = import(format, &variant, crs);
        }
        let entries = entries_of(archive);
        for (at, (_, bytes)) in entries.iter().enumerate() {
            for variant in damaged(bytes) {
                let rebuilt: Vec<(&str, &[u8])> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, (name, original))| {
                        let bytes = if i == at { &variant[..] } else { &original[..] };
                        (name.as_str(), bytes)
                    })
                    .collect();
                let _ = import(format, &stored_zip_of(&rebuilt), crs);
            }
        }
    }
}
