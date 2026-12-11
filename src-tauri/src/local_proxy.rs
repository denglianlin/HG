//! 本机 HTTP 代理：把 `media::handle` 的 HLS 代理经 127.0.0.1 以普通 HTTP 暴露给原生播放器。
//!
//! 背景：iOS 17.0 没有 ManagedMediaSource，App 走原生播放器；源站 m3u8 的
//! Content-Type 是 text/plain，原生 AVFoundation 拒收（MediaError code=4）。
//! `media::handle` 本已能以正确类型（application/vnd.apple.mpegurl）重发清单，
//! 但它挂在 hg:// 自定义协议上，原生播放器取不到。于是起一个只监听回环地址的
//! 极简 HTTP 服务，把同一套逻辑以 http://127.0.0.1:PORT/hls?u=… /seg?u=… 暴露出来。
//! 放行规则：静态种子名单（历代视频 CDN）＋运行时动态学习——站方轮换 CDN 域名
//! 很频繁（qnlycc.cn 2026-11-29 → hfdqcn.cn 2026-12-11），写死名单每次轮换都会
//! 403。动态学习：proxy_play_url 登记清单域名，/hls 返回前从重写后的清单里登记
//! 分片/密钥域名，之后 /seg 才放行。不作通用代理：没在清单里出现过的域名仍拒绝。
//! 不引新依赖：只用已有的 tokio + percent-encoding + url。

use once_cell::sync::Lazy;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use std::collections::HashSet;
use std::io::Write as _;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

static SERVER: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

/// 运行时从播放清单里学到的 CDN 域名（精确主机名）。
static DYNAMIC_HOSTS: Lazy<std::sync::Mutex<HashSet<String>>> =
    Lazy::new(|| std::sync::Mutex::new(HashSet::new()));

const MAX_HEADER_BYTES: usize = 32 * 1024;

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn dec(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().to_string()
}

/// 登记一个 https 目标的域名到动态名单（清单域名、分片/密钥域名都走这里）。
fn register_target_host(raw: &str) {
    let Ok(u) = url::Url::parse(raw) else {
        return;
    };
    if u.scheme() != "https" {
        return;
    }
    let Some(host) = u.host_str() else {
        return;
    };
    if let Ok(mut set) = DYNAMIC_HOSTS.lock() {
        // 防无界增长：轮换再勤也用不到几百个域名，满了就清掉重学。
        if set.len() >= 512 {
            set.clear();
        }
        set.insert(host.to_ascii_lowercase());
    }
}

/// 从重写后的清单正文里学习分片/密钥域名：正文里的地址形如
/// `{origin}/seg?u={enc(原始地址)}`（KEY/MAP 等 URI 属性同样改写），
/// 把 u 参数解码后登记其域名。必须在清单回给播放器之前调用，
/// 这样播放器随后请求分片/密钥时名单已经就绪。
fn learn_hosts_from_playlist(body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    for marker in ["/seg?u=", "/hls?u="] {
        let mut rest = text.as_ref();
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            let end = after
                .find(|c: char| c == '"' || c == '\'' || c.is_whitespace())
                .unwrap_or(after.len());
            register_target_host(&dec(&after[..end]));
            rest = &after[end..];
        }
    }
}

/// 只放行视频 CDN，避免本机服务被当成通用代理。
/// 静态种子名单兜底 + 动态名单覆盖站方轮换的新域名。
fn allowed_target(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if DYNAMIC_HOSTS
        .lock()
        .map(|set| set.contains(&host))
        .unwrap_or(false)
    {
        return true;
    }
    host == "hzjvlo.cn"
        || host.ends_with(".hzjvlo.cn")
        || host == "drleao.cn"
        || host.ends_with(".drleao.cn")
        // 2026-11-29 起：清单 yd-lphu-hls.tjyyjk.cn，分片/密钥 tp*.qnlycc.cn，封面 pic.qnlycc.cn
        || host == "tjyyjk.cn"
        || host.ends_with(".tjyyjk.cn")
        || host == "qnlycc.cn"
        || host.ends_with(".qnlycc.cn")
        // 2026-12-11 起分片/密钥又轮换到 tp*.hfdqcn.cn（动态名单本可自愈，静态也补上兜底）
        || host == "hfdqcn.cn"
        || host.ends_with(".hfdqcn.cn")
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

fn error_response(status: u16) -> Vec<u8> {
    let body = format!("{} {}\n", status, reason(status));
    let mut out = Vec::with_capacity(body.len() + 128);
    let _ = write!(out, "HTTP/1.1 {} {}\r\n", status, reason(status));
    let _ = write!(out, "Content-Type: text/plain\r\n");
    let _ = write!(out, "Content-Length: {}\r\n", body.len());
    let _ = write!(out, "Connection: close\r\n");
    let _ = write!(out, "\r\n");
    out.extend_from_slice(body.as_bytes());
    out
}

/// 解析单段 Range，返回 (start, end_inclusive)；非法或越界返回 None。
fn parse_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    if a.is_empty() {
        // 后缀形式 bytes=-N：取最后 N 字节
        let n: usize = b.trim().parse().ok()?;
        if n == 0 || len == 0 {
            return None;
        }
        let start = len.saturating_sub(n);
        Some((start, len - 1))
    } else {
        let start: usize = a.trim().parse().ok()?;
        if start >= len {
            return None;
        }
        let end = if b.trim().is_empty() {
            len - 1
        } else {
            let e: usize = b.trim().parse().ok()?;
            e.min(len - 1)
        };
        if end < start {
            return None;
        }
        Some((start, end))
    }
}

/// Range 语法合法但起点越界时应回 416；语法本身非法时忽略 Range 回 200。
fn range_out_of_bounds(header: &str, total: usize) -> bool {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return false;
    };
    let Some((a, _)) = spec.split_once('-') else {
        return false;
    };
    if a.is_empty() {
        return false;
    }
    a.trim().parse::<usize>().map(|s| s >= total).unwrap_or(false)
}

/// 把 media::handle 的响应序列化成原始 HTTP（含单段 Range 支持）。
fn build_response(
    resp: tauri::http::Response<Vec<u8>>,
    range: Option<&str>,
    head_only: bool,
) -> Vec<u8> {
    let (parts, body) = resp.into_parts();
    let total = body.len();
    let mut status = parts.status.as_u16();
    let mut content_range: Option<String> = None;
    let mut slice: &[u8] = &body;
    if let Some(r) = range {
        if let Some((start, end)) = parse_range(r, total) {
            status = 206;
            content_range = Some(format!("bytes {start}-{end}/{total}"));
            slice = &body[start..=end];
        } else if range_out_of_bounds(r, total) {
            status = 416;
            content_range = Some(format!("bytes */{total}"));
            slice = &[];
        }
    }
    let mut out = Vec::with_capacity(slice.len() + 512);
    let _ = write!(out, "HTTP/1.1 {} {}\r\n", status, reason(status));
    for (name, value) in parts.headers.iter() {
        let lname = name.as_str().to_ascii_lowercase();
        if lname == "content-length" || lname == "connection" || lname == "content-range" {
            continue;
        }
        let _ = write!(
            out,
            "{}: {}\r\n",
            name.as_str(),
            String::from_utf8_lossy(value.as_bytes())
        );
    }
    if let Some(cr) = &content_range {
        let _ = write!(out, "Content-Range: {cr}\r\n");
    }
    let _ = write!(out, "Content-Length: {}\r\n", slice.len());
    let _ = write!(out, "Connection: close\r\n");
    let _ = write!(out, "Access-Control-Allow-Origin: *\r\n");
    let _ = write!(out, "\r\n");
    if !head_only {
        out.extend_from_slice(slice);
    }
    out
}

/// 读请求行 + 请求头，调 media::handle，返回完整 HTTP 响应字节。
async fn serve(reader: &mut BufReader<TcpStream>, origin: &str) -> Vec<u8> {
    let mut request_line = String::new();
    match reader.read_line(&mut request_line).await {
        Ok(0) | Err(_) => return error_response(400),
        Ok(n) if n > MAX_HEADER_BYTES => return error_response(400),
        Ok(_) => {}
    }
    let mut it = request_line.split_whitespace();
    let method = it.next().unwrap_or("").to_string();
    let mut target = it.next().unwrap_or("").to_string();
    if method.is_empty() || target.is_empty() {
        return error_response(400);
    }
    // 兼容 absolute-form：http://127.0.0.1:PORT/hls?u=…
    if let Some(rest) = target.strip_prefix("http://") {
        target = match rest.find('/') {
            Some(i) => rest[i..].to_string(),
            None => "/".to_string(),
        };
    }
    let mut range: Option<String> = None;
    let mut total = request_line.len();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return error_response(400),
            Ok(n) => {
                total += n;
                if total > MAX_HEADER_BYTES {
                    return error_response(400);
                }
            }
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            }
        }
    }
    if method != "GET" && method != "HEAD" {
        return error_response(405);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    if path != "/hls" && path != "/seg" {
        return error_response(404);
    }
    let target_url = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("u="))
        .map(dec)
        .unwrap_or_default();
    if !allowed_target(&target_url) {
        // 记一笔再拒：否则播放日志里连这一步都看不到，下次换 CDN 又只能靠猜。
        let route = if path == "/hls" { "playlist" } else { "segment_or_key" };
        crate::playback_log::record(
            "proxy.target_denied",
            serde_json::json!({"route": route, "resource": crate::playback_log::resource_id(&target_url)}),
        );
        return error_response(403);
    }
    let resp = crate::media::handle(&path, &query, origin).await;
    if path == "/hls" && resp.status().is_success() {
        // 清单回给播放器之前先把分片/密钥域名学进动态名单，
        // 否则站方一轮换 CDN，分片/密钥就会被自己的白名单 403（code=3）。
        learn_hosts_from_playlist(resp.body());
    }
    build_response(resp, range.as_deref(), method == "HEAD")
}

async fn handle_conn(stream: TcpStream, origin: String) {
    let mut reader = BufReader::new(stream);
    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        serve(&mut reader, &origin),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => error_response(400),
    };
    let mut stream = reader.into_inner();
    let _ = stream.write_all(&response).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn run_server(listener: TcpListener, origin: String) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let origin = origin.clone();
                tauri::async_runtime::spawn(async move {
                    handle_conn(stream, origin).await;
                });
            }
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

/// 首次调用时启动本机服务并返回基址（http://127.0.0.1:PORT），之后复用。
async fn ensure_origin() -> Result<String, String> {
    let mut guard = SERVER.lock().await;
    if let Some(origin) = guard.as_ref() {
        return Ok(origin.clone());
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("本地代理启动失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("本地代理取端口失败: {e}"))?
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let origin_for_task = origin.clone();
    tauri::async_runtime::spawn(async move {
        run_server(listener, origin_for_task).await;
    });
    *guard = Some(origin.clone());
    Ok(origin)
}

/// 取本机 HTTP 代理的播放清单地址（原生播放器用）。
#[tauri::command]
pub async fn proxy_play_url(src: String) -> Result<String, String> {
    if !(src.starts_with("http://") || src.starts_with("https://")) {
        return Err("只支持 http(s) 播放地址".into());
    }
    // 清单地址来自站点 API，是可信入口：先登记其域名，
    // 这样连清单域名本身轮换了也能放行，不必等静态名单更新。
    register_target_host(&src);
    let origin = ensure_origin().await?;
    Ok(format!("{origin}/hls?u={}", enc(&src)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_range("bytes=0-9999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=abc-", 1000), None);
        assert!(range_out_of_bounds("bytes=1000-", 1000));
        assert!(!range_out_of_bounds("bytes=abc-", 1000));
        assert!(!range_out_of_bounds("bytes=-200", 1000));
    }

    #[test]
    fn target_allowlist() {
        assert!(allowed_target(
            "https://yd-lphu-long.hzjvlo.cn/videos5/a/a.m3u8?auth_key=1"
        ));
        assert!(allowed_target(
            "https://tp2.drleao.cn/videos5/a/crypt.key?auth_key=1"
        ));
        // 2026-11-29 起的新 CDN：清单、分片/密钥、封面
        assert!(allowed_target(
            "https://yd-lphu-hls.tjyyjk.cn/videos5/a/a.m3u8?auth_key=1"
        ));
        assert!(allowed_target(
            "https://tp8.qnlycc.cn/videos5/a/crypt.key?auth_key=1"
        ));
        assert!(allowed_target("https://pic.qnlycc.cn/videos5/a/cover.jpg"));
        // 2026-12-11 起分片/密钥轮换到 hfdqcn.cn
        assert!(allowed_target(
            "https://tp1.hfdqcn.cn/videos5/a/crypt.key?auth_key=1"
        ));
        assert!(!allowed_target("https://evil.example/a.m3u8"));
        assert!(!allowed_target("http://hzjvlo.cn/a.m3u8"));
    }

    #[test]
    fn dynamic_allowlist_learns_rotated_hosts() {
        // 没学过的域名先拒绝；从重写后的清单里学到之后放行。
        assert!(!allowed_target(
            "https://tp9.rotation-test.example/videos5/a/a0.ts?auth_key=1"
        ));
        let playlist = format!(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1:9/seg?u={}\"\nhttp://127.0.0.1:9/seg?u={}\n",
            enc("https://tp9.rotation-test.example/videos5/a/crypt.key?auth_key=1"),
            enc("https://tp9.rotation-test.example/videos5/a/a0.ts?auth_key=1")
        );
        learn_hosts_from_playlist(playlist.as_bytes());
        assert!(allowed_target(
            "https://tp9.rotation-test.example/videos5/a/a0.ts?auth_key=1"
        ));
        // http 不登记、也不放行。
        register_target_host("http://tp8.rotation-test.example/a.ts");
        assert!(!allowed_target(
            "http://tp8.rotation-test.example/a.ts"
        ));
    }
}
