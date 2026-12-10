use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use cipher::block_padding::Pkcs7;
use cipher::{BlockEncryptMut, KeyInit};
use image::{DynamicImage, GenericImageView};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::http;
use crate::logbuf;
use crate::ocr::{self, BBox};

const VERIFY_GET: &str = "https://kns.cnki.net/verify-api/get";
const VERIFY_CHECK: &str = "https://kns.cnki.net/verify-api/web/check";
const ATTEMPTS: u8 = 3;
const VERIFY_GAP: Duration = Duration::from_millis(3000);

struct VerifyGate {
    next: Option<Instant>,
    until: Option<Instant>,
}

fn verify_gate() -> &'static Mutex<VerifyGate> {
    static GATE: Mutex<VerifyGate> = Mutex::new(VerifyGate { next: None, until: None });
    &GATE
}

async fn before_verify() {
    loop {
        let wait = {
            let mut gate = verify_gate().lock().unwrap_or_else(|err| err.into_inner());
            let now = Instant::now();
            let cool = gate.until.filter(|time| *time > now);
            let pace = gate.next.filter(|time| *time > now);
            let until = match (cool, pace) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (Some(time), None) | (None, Some(time)) => Some(time),
                (None, None) => None,
            };
            if let Some(until) = until {
                until.saturating_duration_since(now)
            } else {
                gate.next = Some(now + VERIFY_GAP);
                Duration::ZERO
            }
        };
        if wait.is_zero() {
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

fn rate_limited(err: &Error) -> bool {
    let text = err.to_string();
    text.contains("请求次数超限") || text.contains("分钟后再试")
}

fn wait_secs(text: &str) -> u64 {
    let Some(mark) = text.find("分钟") else {
        return 60;
    };
    let digits: String = text[..mark]
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits.parse::<u64>().map(|mins| (mins.max(1) * 60).min(180)).unwrap_or(60)
}

fn arm_cooldown(err: &Error) -> Option<u64> {
    let secs = wait_secs(&err.to_string());
    let until = Instant::now() + Duration::from_secs(secs);
    let mut gate = verify_gate().lock().unwrap_or_else(|err| err.into_inner());
    let announce = gate.until.map(|old| until > old + Duration::from_secs(2)).unwrap_or(true);
    if gate.until.map(|old| old < until).unwrap_or(true) {
        gate.until = Some(until);
    }
    announce.then_some(secs)
}

macro_rules! solve_attempts {
    ($kind:expr, $call:expr) => {{
        async {
            let kind: &str = $kind;
            let mut last = Error::msg(format!("{kind}未通过"));
            let mut attempt = 1u8;
            let mut spared = false;
            while attempt <= ATTEMPTS {
                match $call.await {
                    Ok(open) => {
                        logbuf::line(format!("{kind}已通过"));
                        return Ok(open);
                    }
                    Err(err) if rate_limited(&err) => {
                        if let Some(secs) = arm_cooldown(&err) {
                            logbuf::line(format!("{kind}请求过多, 暂停 {secs} 秒"));
                        }
                        if !spared {
                            spared = true;
                            last = err;
                            continue;
                        }
                        return Err(Error::msg(format!("{kind}未通过: {err}")));
                    }
                    Err(err) => {
                        logbuf::line(format!("{kind}第 {attempt} 次未通过: {err}"));
                        last = err;
                        attempt += 1;
                        if attempt <= ATTEMPTS {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            }
            Err(Error::msg(format!("{kind}未通过: {last}")))
        }
    }};
}

#[allow(dead_code)]
struct Hit {
    text: String,
    point: Point,
}

#[allow(dead_code)]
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
    Err(Error::msg("这一页仍是点选验证, 先回到队列"))
}

async fn pass_slide(page: &str, ident: &str, captcha_id: &str, return_url: &str) -> Result<(String, String)> {
    let _ = http::get_once(page).await;
    let open = solve_attempts!("滑块验证", slide_once(page, ident, captcha_id, return_url)).await?;
    Ok((open, captcha_id.to_string()))
}

async fn slide_once(page: &str, ident: &str, captcha_id: &str, return_url: &str) -> Result<String> {
    before_verify().await;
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
    let x_px = slide_x(&background, &piece)?;
    let width = image::load_from_memory(&background)
        .map(|img| img.width())
        .unwrap_or(310)
        .max(1);
    let x = ((310.0 * f64::from(x_px) / f64::from(width)).round() as i32).clamp(0, 309);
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
    before_verify().await;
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

#[allow(dead_code)]
async fn click_once(
    page: &str,
    captcha_type: &str,
    ident: &str,
    captcha_id: &str,
    return_url: &str,
) -> Result<String> {
    before_verify().await;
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
    let points = locate_points(&image, &words).await?;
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
    before_verify().await;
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

#[allow(dead_code)]
async fn locate_points(image: &[u8], words: &[String]) -> Result<Vec<Point>> {
    let backend = config_backend()?;
    logbuf::line(format!("识别后端 {} {}", backend.name, backend.url));
    let img = image::load_from_memory(image).map_err(|err| Error::msg(format!("验证码图片无法打开: {err}")))?;
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Err(Error::msg("验证码图片是空的"));
    }
    let mut boxes = ocr::detect(&backend, image).await?;
    boxes.retain(|bbox| area(bbox) >= 16 && bbox.x2 > bbox.x1 && bbox.y2 > bbox.y1);
    boxes.sort_by_key(|bbox| std::cmp::Reverse(area(bbox)));
    if boxes.len() > 12 {
        boxes.truncate(12);
    }
    if boxes.is_empty() {
        return Err(Error::msg("图上没有检出文字"));
    }
    let charset = target_charset(words);
    let mut hits = Vec::with_capacity(boxes.len());
    for bbox in &boxes {
        let png = crop_png(&img, bbox, width, height)?;
        let text = ocr::recognize(&backend, &png, &charset).await?;
        hits.push(Hit {
            text,
            point: to_point(bbox, width, height),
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

#[allow(dead_code)]
fn config_backend() -> Result<crate::config::OcrBackend> {
    crate::config::load()?.active()
}

#[allow(dead_code)]
fn target_charset(words: &[String]) -> String {
    let mut out = String::new();
    for word in words {
        for ch in word.chars() {
            if !out.contains(ch) {
                out.push(ch);
            }
        }
    }
    out
}

#[allow(dead_code)]
fn crop_png(img: &DynamicImage, bbox: &BBox, width: u32, height: u32) -> Result<Vec<u8>> {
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

#[allow(dead_code)]
fn to_point(bbox: &BBox, width: u32, height: u32) -> Point {
    let cx = (f64::from(bbox.x1) + f64::from(bbox.x2)) / 2.0;
    let cy = (f64::from(bbox.y1) + f64::from(bbox.y2)) / 2.0;
    let x = (310.0 * cx / f64::from(width)).round() as i32;
    let y = (155.0 * cy / f64::from(height)).round() as i32;
    Point {
        x: x.clamp(0, 309),
        y: y.clamp(0, 154),
    }
}

#[allow(dead_code)]
fn area(bbox: &BBox) -> u32 {
    bbox.x2.saturating_sub(bbox.x1).saturating_add(1) * bbox.y2.saturating_sub(bbox.y1).saturating_add(1)
}

#[allow(dead_code)]
fn word_score(hit: &Hit, word: &str) -> f32 {
    if hit.text == word {
        1.0
    } else if word.chars().count() == 1 && hit.text.contains(word) {
        0.5
    } else {
        0.0
    }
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
