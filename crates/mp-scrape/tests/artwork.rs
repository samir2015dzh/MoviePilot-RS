//! 对照 `contracts/scraping/artwork.json` 回放下载图片的校验与格式规范。
//!
//! JPEG、PNG、SVG 原样保留时比较后缀与“内容未改变”；WebP 转 PNG 时解码输出的 PNG，比较颜色模式、尺寸，
//! 无损输入再比较像素（Pillow `tobytes()` 的 SHA-256），有损输入的像素取决于解码器实现，不比较。

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_scrape::artwork::normalize_artwork;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/scraping/artwork.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// 解码 PNG：颜色模式（Pillow 名称）、尺寸与像素摘要。
fn png_info(content: &[u8]) -> (String, [u32; 2], String) {
    let decoder = png::Decoder::new(std::io::Cursor::new(content));
    let mut reader = decoder.read_info().expect("输出是 PNG");
    let mut buf = vec![0; reader.output_buffer_size().expect("缓冲区大小")];
    let frame = reader.next_frame(&mut buf).expect("解码 PNG");
    let mode = match frame.color_type {
        png::ColorType::Rgb => "RGB",
        png::ColorType::Rgba => "RGBA",
        other => panic!("意外的颜色类型 {other:?}"),
    };
    assert_eq!(frame.bit_depth, png::BitDepth::Eight);
    let pixels = &buf[..frame.buffer_size()];
    (
        mode.to_owned(),
        [frame.width, frame.height],
        hex(&Sha256::digest(pixels)),
    )
}

#[test]
fn artwork_contract() {
    let contract = contract();
    let cases = contract["cases"].as_array().expect("cases");
    assert_eq!(
        cases.len() as u64,
        contract["meta"]["count"].as_u64().unwrap()
    );
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let input = STANDARD
            .decode(case["input"].as_str().unwrap())
            .expect("base64");
        let result = normalize_artwork(&input);
        if let Some(class) = case.get("raises").and_then(Value::as_str) {
            let err = result.expect_err(name);
            assert_eq!(err.class, class, "{name}");
            assert_eq!(err.message, case["message"].as_str().unwrap(), "{name}");
            continue;
        }
        let (content, suffix) = result.unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(suffix, case["suffix"].as_str().unwrap(), "{name}");
        assert_eq!(content == input, case["same"].as_bool().unwrap(), "{name}");
        if let Some(expected) = case.get("png") {
            let (mode, size, pixels) = png_info(&content);
            assert_eq!(mode, expected["mode"].as_str().unwrap(), "{name}");
            assert_eq!(Value::from(size.to_vec()), expected["size"], "{name}");
            if !case.get("lossy").and_then(Value::as_bool).unwrap_or(false) {
                assert_eq!(
                    pixels,
                    expected["pixels_sha256"].as_str().unwrap(),
                    "{name}"
                );
            }
        }
    }
}

/// 超过两倍像素上限的图片按 Pillow 的解压炸弹错误拒绝。
#[test]
fn decompression_bomb_is_rejected() {
    // 8 位灰度 PNG，IHDR 声明 20000×10000（2 亿像素，超过 2×89478485），后接空 IDAT；Python 结果相同。
    let mut content = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&20000u32.to_be_bytes());
    ihdr.extend_from_slice(&10000u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    content.extend_from_slice(&13u32.to_be_bytes());
    let mut chunk = b"IHDR".to_vec();
    chunk.extend_from_slice(&ihdr);
    content.extend_from_slice(&chunk);
    content.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
    content.extend_from_slice(&0u32.to_be_bytes());
    content.extend_from_slice(b"IDAT");
    content.extend_from_slice(&crc32fast::hash(b"IDAT").to_be_bytes());
    let err = normalize_artwork(&content).expect_err("超大图片");
    assert_eq!(err.class, "DecompressionBombError");
    assert_eq!(
        err.message,
        "Image size (200000000 pixels) exceeds limit of 178956970 pixels, could be decompression bomb DOS attack."
    );
}
