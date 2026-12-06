use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use cipher::block_padding::Pkcs7;
use cipher::{BlockEncryptMut, KeyInit};
use ddddocr::{BBox, CharacterProbability, Charset, Ddddocr};
use image::{DynamicImage, GenericImageView};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::http;
use crate::logbuf;
use crate::paths;

const VERIFY_GET: &str = "https://kns.cnki.net/verify-api/get";
const VERIFY_CHECK: &str = "https://kns.cnki.net/verify-api/web/check";
const ATTEMPTS: u8 = 3;

struct Models {
    ocr: Ddddocr<'static>,
    det: Ddddocr<'static>,
}

struct Hit {
    text: String,
    prob: CharacterProbability,
    point: Point,
}

#[derive(Clone, Copy, Serialize)]
struct Point {
    x: i32,
    y: i32,
}

pub async fn pass_click_word(page: &str) -> Result<(String, String)> {
    let (captcha_type, ident, captcha_id, return_url) = parse_verify_page(page)?;
    if captcha_type == "blockPuzzle" {
        return pass_slide(page, &ident, &captcha_id, &return_url).await;
    }
    if !captcha_type.is_empty() && captcha_type != "clickWord" {
        return Err(Error::msg(format!("遇到的是 {captcha_type} 验证, 目前不能自动通过")));
    }
    let captcha_type = if captcha_type.is_empty() {
        "clickWord"
    } else {
        captcha_type.as_str()
    };
    let mut last = Error::msg("点选验证未通过");
    for attempt in 1..=ATTEMPTS {
        match click_once(page, captcha_type, &ident, &captcha_id, &return_url).await {
            Ok(open) => {
                logbuf::line("点选验证已通过");
                return Ok((open, captcha_id));
            }
            Err(err) => {
                logbuf::line(format!("点选验证第 {attempt} 次未通过: {err}"));
                last = err;
            }
        }
    }
    Err(Error::msg(format!("点选验证未通过: {last}")))
}

async fn pass_slide(page: &str, ident: &str, captcha_id: &str, return_url: &str) -> Result<(String, String)> {
    let mut last = Error::msg("滑块验证未通过");
    for attempt in 1..=ATTEMPTS {
        match slide_once(page, ident, captcha_id, return_url).await {
            Ok(open) => {
                logbuf::line("滑块验证已通过");
                return Ok((open, captcha_id.to_string()));
            }
            Err(err) => {
                logbuf::line(format!("滑块验证第 {attempt} 次未通过: {err}"));
                last = err;
            }
        }
    }
    Err(Error::msg(format!("滑块验证未通过: {last}")))
}

async fn slide_once(page: &str, ident: &str, captcha_id: &str, return_url: &str) -> Result<String> {
    let body = serde_json::json!({
        "captchaType": "blockPuzzle",
        "clientUid": client_uid(),
        "ident": ident,
        "captchaId": captcha_id,
        "ts": now_millis(),
    });
    let got = http::post_json_origin(VERIFY_GET, &body.to_string(), page, "https://kns.cnki.net").await?;
    let resp: Value = serde_json::from_slice(&got.body)
        .map_err(|_| Error::msg(format!("验证码响应无法解析 (HTTP {})", got.status)))?;
    if !code_ok(&resp["code"]) || !resp["data"].is_object() {
        let msg = resp["message"].as_str().unwrap_or("").trim();
        let msg = if msg.is_empty() { "知网没有返回滑块图片" } else { msg };
        return Err(Error::msg(msg));
    }
    let data = &resp["data"];
    let background = decode_image(data["originalImageBase64"].as_str().unwrap_or(""))?;
    let piece = decode_image(data["jigsawImageBase64"].as_str().unwrap_or(""))?;
    let x = slide_x(&background, &piece)?;
    let plain = format!(r#"{{"x":{x},"y":5}}"#);
    let point_json = encrypt_point(&plain, data["secretKey"].as_str().unwrap_or(""))?;
    let token = data["token"].as_str().unwrap_or("");
    let check_body = serde_json::json!({
        "captchaType": "blockPuzzle",
        "pointJson": point_json,
        "token": token,
        "ident": ident,
        "returnUrl": return_url,
    });
    let checked = http::post_json_origin(VERIFY_CHECK, &check_body.to_string(), page, "https://kns.cnki.net").await?;
    let check: Value = serde_json::from_slice(&checked.body)
        .map_err(|_| Error::msg(format!("验证结果无法解析 (HTTP {})", checked.status)))?;
    if !code_ok(&check["code"]) {
        let msg = check["message"].as_str().unwrap_or("").trim();
        let msg = if msg.is_empty() { "滑块位置未被接受" } else { msg };
        return Err(Error::msg(msg));
    }
    let mut ret = check["data"]["returnUrl"].as_str().unwrap_or("").trim().to_string();
    if !ret.is_empty() && !ret.contains("captchaId=") {
        if ret.contains('?') {
            ret.push_str("&captchaId=");
        } else {
            ret.push_str("?captchaId=");
        }
        ret.push_str(captcha_id);
    }
    Ok(ret)
}

fn slide_x(background: &[u8], piece: &[u8]) -> Result<i32> {
    let bg = image::load_from_memory(background)
        .map_err(|err| Error::msg(format!("滑块背景无法打开: {err}")))?
        .to_rgba8();
    let piece = image::load_from_memory(piece)
        .map_err(|err| Error::msg(format!("滑块图无法打开: {err}")))?
        .to_rgba8();
    let (pw, ph) = piece.dimensions();
    let (bw, bh) = bg.dimensions();
    if pw == 0 || ph == 0 || bw <= pw || bh < ph {
        return Err(Error::msg("滑块图片尺寸无效"));
    }
    let mut border = Vec::new();
    for y in 0..ph {
        for x in 0..pw {
            let pixel = piece.get_pixel(x, y);
            if pixel[3] < 200 {
                continue;
            }
            let lum = (u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2])) / 3;
            if lum <= 180 || !piece_edge(&piece, x, y) {
                continue;
            }
            border.push((x, y, pixel[0], pixel[1], pixel[2]));
        }
    }
    if border.is_empty() {
        return Err(Error::msg("滑块图没有可用的边缘"));
    }
    let mut best_x = 0i32;
    let mut best = i64::MAX;
    for ox in 0..=(bw - pw) {
        let mut sad = 0i64;
        for &(x, y, r, g, b) in &border {
            let pixel = bg.get_pixel(ox + x, y);
            sad += (i64::from(pixel[0]) - i64::from(r)).abs();
            sad += (i64::from(pixel[1]) - i64::from(g)).abs();
            sad += (i64::from(pixel[2]) - i64::from(b)).abs();
        }
        if sad < best {
            best = sad;
            best_x = ox as i32;
        }
    }
    Ok(best_x)
}

fn piece_edge(piece: &image::RgbaImage, x: u32, y: u32) -> bool {
    let (pw, ph) = piece.dimensions();
    for (dx, dy) in [(1i32, 0i32), (-1, 0), (0, 1), (0, -1)] {
        let xx = x as i32 + dx;
        let yy = y as i32 + dy;
        if xx < 0 || yy < 0 || xx >= pw as i32 || yy >= ph as i32 {
            return true;
        }
        if piece.get_pixel(xx as u32, yy as u32)[3] < 40 {
            return true;
        }
    }
    false
}

async fn click_once(
    page: &str,
    captcha_type: &str,
    ident: &str,
    captcha_id: &str,
    return_url: &str,
) -> Result<String> {
    let body = serde_json::json!({
        "captchaType": captcha_type,
        "clientUid": client_uid(),
        "ident": ident,
        "captchaId": captcha_id,
        "ts": now_millis(),
    });
    let got = http::post_json_origin(
        VERIFY_GET,
        &body.to_string(),
        page,
        "https://kns.cnki.net",
    )
    .await?;
    let resp: Value = serde_json::from_slice(&got.body)
        .map_err(|_| Error::msg(format!("验证码响应无法解析 (HTTP {})", got.status)))?;
    if !code_ok(&resp["code"]) || !resp["data"].is_object() {
        let msg = resp["message"].as_str().unwrap_or("").trim();
        let msg = if msg.is_empty() {
            "知网没有返回验证码图片"
        } else {
            msg
        };
        return Err(Error::msg(msg));
    }
    let data = &resp["data"];
    let words: Vec<String> = data["wordList"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if words.is_empty() {
        return Err(Error::msg("验证码没有给出要点的字"));
    }
    let image = decode_image(data["originalImageBase64"].as_str().unwrap_or(""))?;
    logbuf::line(format!("知网点选验证, 依次点击 {}", words.join(" ")));
    let points = locate_points(&image, &words)?;
    let plain = serde_json::to_string(&points).map_err(|err| Error::msg(err.to_string()))?;
    let point_json = encrypt_point(&plain, data["secretKey"].as_str().unwrap_or(""))?;
    let token = data["token"].as_str().unwrap_or("");
    let check_body = serde_json::json!({
        "captchaType": captcha_type,
        "pointJson": point_json,
        "token": token,
        "ident": ident,
        "returnUrl": return_url,
    });
    let checked = http::post_json_origin(
        VERIFY_CHECK,
        &check_body.to_string(),
        page,
        "https://kns.cnki.net",
    )
    .await?;
    let check: Value = serde_json::from_slice(&checked.body)
        .map_err(|_| Error::msg(format!("验证结果无法解析 (HTTP {})", checked.status)))?;
    if !code_ok(&check["code"]) {
        let msg = check["message"].as_str().unwrap_or("").trim();
        let msg = if msg.is_empty() { "坐标未被接受" } else { msg };
        return Err(Error::msg(msg));
    }
    let mut ret = check["data"]["returnUrl"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if !ret.is_empty() && !ret.contains("captchaId=") {
        if ret.contains('?') {
            ret.push_str("&captchaId=");
        } else {
            ret.push_str("?captchaId=");
        }
        ret.push_str(captcha_id);
    }
    Ok(ret)
}

fn parse_verify_page(raw: &str) -> Result<(String, String, String, String)> {
    let url = Url::parse(raw).map_err(|err| Error::msg(format!("验证页地址无效: {err}")))?;
    let captcha_type = query_raw(&url, "captchaType");
    let captcha_type = urlencoding_decode(&captcha_type);
    let ident = query_raw(&url, "ident");
    let captcha_id = query_raw(&url, "captchaId");
    let return_url = query_raw(&url, "returnUrl");
    if ident.is_empty() || captcha_id.is_empty() {
        return Err(Error::msg("验证页缺少 ident 或 captchaId"));
    }
    Ok((captcha_type, ident, captcha_id, return_url))
}

fn query_raw(url: &Url, key: &str) -> String {
    for part in url.query().unwrap_or("").split('&') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name == key {
            return value.to_string();
        }
    }
    String::new()
}

fn urlencoding_decode(value: &str) -> String {
    let bytes = value.replace('+', " ");
    let mut out = Vec::new();
    let raw = bytes.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(byte) = u8::from_str_radix(std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn code_ok(code: &Value) -> bool {
    match code {
        Value::Number(n) => n.as_i64() == Some(0) || n.as_f64() == Some(0.0),
        Value::String(s) => s.trim().trim_matches('"') == "0",
        _ => false,
    }
}

fn client_uid() -> String {
    if let Some(id) = crate::lane::current() {
        return crate::lane::client_uid(id);
    }
    let mut uid = uid_slot().lock().unwrap_or_else(|err| err.into_inner());
    if uid.is_empty() {
        *uid = uuid::Uuid::new_v4().to_string();
    }
    uid.clone()
}

pub fn reset_client_uid() {
    if let Some(id) = crate::lane::current() {
        crate::lane::reset_uid(id);
        return;
    }
    let mut uid = uid_slot().lock().unwrap_or_else(|err| err.into_inner());
    *uid = uuid::Uuid::new_v4().to_string();
}

fn uid_slot() -> &'static Mutex<String> {
    static UID: Mutex<String> = Mutex::new(String::new());
    &UID
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn decode_image(raw: &str) -> Result<Vec<u8>> {
    let mut text = raw.trim();
    if let Some((head, rest)) = text.split_once(',') {
        if head.to_ascii_lowercase().contains("base64") {
            text = rest;
        }
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.as_bytes()));
    match decoded {
        Ok(bytes) if !bytes.is_empty() => Ok(bytes),
        _ => Err(Error::msg("验证码图片无法解码")),
    }
}

fn read_beside_exe(name: &str) -> Result<Vec<u8>> {
    let path = paths::runtime_dir().join(name);
    std::fs::read(&path).map_err(|err| {
        Error::msg(format!(
            "找不到和程序放在一起的 {}: {err}",
            path.display()
        ))
    })
}

fn models() -> Result<&'static Models> {
    static MODELS: OnceLock<Models> = OnceLock::new();
    if let Some(models) = MODELS.get() {
        return Ok(models);
    }
    let charset_text = String::from_utf8(read_beside_exe("common.json")?)
        .map_err(|err| Error::msg(format!("字表不是 UTF-8: {err}")))?;
    let charset: Charset = charset_text
        .parse()
        .map_err(|err| Error::msg(format!("字表无法解析: {err}")))?;
    let ocr_bytes: &'static [u8] = Box::leak(read_beside_exe("common.onnx")?.into_boxed_slice());
    let det_bytes: &'static [u8] = Box::leak(read_beside_exe("common_det.onnx")?.into_boxed_slice());
    let ocr = Ddddocr::new(ocr_bytes, charset)
        .map_err(|err| Error::msg(format!("识别模型无法加载: {err}")))?;
    let det = Ddddocr::new_model(det_bytes)
        .map_err(|err| Error::msg(format!("检测模型无法加载: {err}")))?;
    Ok(MODELS.get_or_init(|| Models { ocr, det }))
}

fn locate_points(image: &[u8], words: &[String]) -> Result<Vec<Point>> {
    let models = models()?;
    let img = image::load_from_memory(image).map_err(|err| Error::msg(format!("验证码图片无法打开: {err}")))?;
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Err(Error::msg("验证码图片是空的"));
    }
    let mut boxes = models
        .det
        .detection(image)
        .map_err(|err| Error::msg(format!("文字检测失败: {err}")))?;
    boxes.retain(|bbox| area(*bbox) >= 16 && bbox.x2 > bbox.x1 && bbox.y2 > bbox.y1);
    boxes.sort_by_key(|bbox| std::cmp::Reverse(area(*bbox)));
    if boxes.len() > 12 {
        boxes.truncate(12);
    }
    if boxes.is_empty() {
        return Err(Error::msg("图上没有检出文字"));
    }
    let mut hits = Vec::with_capacity(boxes.len());
    for bbox in &boxes {
        let png = crop_png(&img, *bbox, width, height)?;
        let text = models
            .ocr
            .classification(&png)
            .map_err(|err| Error::msg(format!("文字识别失败: {err}")))?;
        let prob = models
            .ocr
            .classification_probability(&png)
            .map_err(|err| Error::msg(format!("文字识别失败: {err}")))?;
        hits.push(Hit {
            text,
            prob,
            point: to_point(*bbox, width, height),
        });
    }
    let mut pairs = Vec::new();
    for (wi, word) in words.iter().enumerate() {
        for (bi, hit) in hits.iter().enumerate() {
            pairs.push((word_score(hit, word), wi, bi));
        }
    }
    pairs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut taken_word = vec![false; words.len()];
    let mut taken_box = vec![false; hits.len()];
    let mut chosen = vec![None; words.len()];
    for (rank, wi, bi) in pairs {
        if rank <= 0.0 || taken_word[wi] || taken_box[bi] {
            continue;
        }
        taken_word[wi] = true;
        taken_box[bi] = true;
        chosen[wi] = Some(bi);
    }
    let mut points = Vec::with_capacity(words.len());
    for (wi, slot) in chosen.into_iter().enumerate() {
        let Some(bi) = slot else {
            return Err(Error::msg(format!("没有对上 \"{}\"", words[wi])));
        };
        points.push(hits[bi].point);
    }
    Ok(points)
}

fn crop_png(img: &DynamicImage, bbox: BBox, width: u32, height: u32) -> Result<Vec<u8>> {
    let pad = 3u32;
    let x1 = bbox.x1.saturating_sub(pad);
    let y1 = bbox.y1.saturating_sub(pad);
    let x2 = (bbox.x2 + pad).min(width.saturating_sub(1));
    let y2 = (bbox.y2 + pad).min(height.saturating_sub(1));
    if x2 < x1 || y2 < y1 {
        return Err(Error::msg("文字框无效"));
    }
    let tile = image::imageops::crop_imm(img, x1, y1, x2 - x1 + 1, y2 - y1 + 1).to_image();
    let mut buf = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(tile)
        .write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|err| Error::msg(format!("裁剪编码失败: {err}")))?;
    Ok(buf.into_inner())
}

fn to_point(bbox: BBox, width: u32, height: u32) -> Point {
    let cx = (f64::from(bbox.x1) + f64::from(bbox.x2)) / 2.0;
    let cy = (f64::from(bbox.y1) + f64::from(bbox.y2)) / 2.0;
    let x = (310.0 * cx / f64::from(width)).round() as i32;
    let y = (155.0 * cy / f64::from(height)).round() as i32;
    Point {
        x: x.clamp(0, 309),
        y: y.clamp(0, 154),
    }
}

fn area(bbox: BBox) -> u32 {
    bbox.x2.saturating_sub(bbox.x1).saturating_add(1) * bbox.y2.saturating_sub(bbox.y1).saturating_add(1)
}

fn word_score(hit: &Hit, word: &str) -> f32 {
    let mut score = char_score(&hit.prob, word);
    if hit.text == word {
        score += 1.0;
    } else if word.chars().count() == 1 && hit.text.contains(word) {
        score += 0.5;
    }
    score
}

fn char_score(prob: &CharacterProbability, word: &str) -> f32 {
    let Some(idx) = prob.charset.iter().position(|item| item == word) else {
        return 0.0;
    };
    let mut best = 0.0f32;
    for step in &prob.probability {
        if idx < step.len() && step[idx] > best {
            best = step[idx];
        }
    }
    best
}

fn encrypt_point(plain: &str, key: &str) -> Result<String> {
    if key.is_empty() {
        return Ok(plain.to_string());
    }
    let bytes = match key.len() {
        16 => encrypt_aes128(plain.as_bytes(), key.as_bytes())?,
        24 => encrypt_aes192(plain.as_bytes(), key.as_bytes())?,
        32 => encrypt_aes256(plain.as_bytes(), key.as_bytes())?,
        _ => return Err(Error::msg("secretKey 不能作为 AES 密钥")),
    };
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn encrypt_aes128(plain: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let enc = ecb::Encryptor::<aes::Aes128>::new_from_slice(key)
        .map_err(|_| Error::msg("secretKey 不能作为 AES 密钥"))?;
    encrypt_padded(enc, plain)
}

fn encrypt_aes192(plain: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let enc = ecb::Encryptor::<aes::Aes192>::new_from_slice(key)
        .map_err(|_| Error::msg("secretKey 不能作为 AES 密钥"))?;
    encrypt_padded(enc, plain)
}

fn encrypt_aes256(plain: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let enc = ecb::Encryptor::<aes::Aes256>::new_from_slice(key)
        .map_err(|_| Error::msg("secretKey 不能作为 AES 密钥"))?;
    encrypt_padded(enc, plain)
}

fn encrypt_padded<E: BlockEncryptMut>(mut enc: E, plain: &[u8]) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; plain.len() + 16];
    buf[..plain.len()].copy_from_slice(plain);
    let out = enc
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
        .map_err(|_| Error::msg("AES 填充失败"))?;
    Ok(out.to_vec())
}
