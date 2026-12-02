//! Windows 系统代理检测、本机端口兜底与"实时跟随"切换客户端。
//!
//! 三层设计（与浏览器行为对齐，国内网盘不受代理开关影响）：
//! 1. 共享客户端（国内网盘/OneDrive）**永远直连**——不钉代理，Clash 开关不影响它们
//! 2. 国际网盘驱动（Dropbox/Box/Google）用 `SwitchingClient`：**每次请求前**
//!    重新探测代理状态（注册表 → 本机端口兜底），开关实时跟随
//! 3. 预览/传输的下载客户端在每次取链接时选择"走代理"或"直连"两个预建客户端
//!
//! 代理来源优先级：注册表 ProxyEnable/ProxyServer（含 per-protocol 与 socks=
//! 形态）→ 本机常见代理端口探测（Clash 系 7890、v2rayN 10809 等）。
//! PAC（AutoConfigURL）无法在 Rust 侧求值：只设了 PAC 时视为无代理并提示。
//! `ALLPAN_NO_PROXY=1` 关闭兜底探测。

use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::Client;
use reqwest::ClientBuilder;

/// 本机端口兜底探测的候选（Clash 系 7890/7897、v2rayN 10809/10808、其他 2080/7891）
const FALLBACK_PORTS: [u16; 6] = [7890, 7897, 10809, 10808, 2080, 7891];
/// 兜底探测结果的保鲜期：代理开关变化最多延迟这个时长被感知
const FALLBACK_TTL: Duration = Duration::from_secs(5);

/// 当前生效的代理地址（注册表 → 本机端口兜底），None = 直连。
/// 每次调用实时重读注册表 + 重探本机端口（微秒/毫秒级操作），
/// 所以代理开关变化会被下一次请求立即感知。
/// 客户端带了自定义 dns_resolver 时不能再用代理（回环代理地址会被公网 DNS
/// 过滤器拒绝），调用方需按结果二选一
pub fn detect() -> Option<String> {
    if std::env::var("ALLPAN_NO_PROXY").as_deref() == Ok("1") {
        return None;
    }
    registry_proxy().or_else(fallback_port)
}

/// 未检测到任何代理时的提示（只在 OAuth 换令牌失败路径打印，避免刷屏）
pub fn hint_when_missing() {
    if detect().is_none() {
        eprintln!(
            "[allpan] 未检测到 Windows 系统代理（注册表 ProxyEnable/ProxyServer 为空），\
             本机常见代理端口也没有服务。若浏览器走的是扩展代理或 PAC，\
             请在代理工具里开启「系统代理」或 TUN 模式，或设置环境变量 HTTPS_PROXY"
        );
    }
}

/// 应用到客户端构建器（直连时原样返回）。
/// 注意：builder 上不要再挂自定义 dns_resolver——代理地址 127.0.0.1 会被
/// 公网 IP 过滤器拒绝；带 resolver 的客户端按 detect() 自行二选一
pub fn apply(builder: ClientBuilder) -> ClientBuilder {
    match detect() {
        Some(url) => match reqwest::Proxy::all(&url) {
            Ok(proxy) => {
                eprintln!("[allpan] 国际网盘请求将经由代理 {url}");
                builder.proxy(proxy).connect_timeout(Duration::from_secs(15))
            }
            Err(e) => {
                // 注册表畸形串已在 normalize 拦截，这里兜底走直连而不是 panic
                eprintln!("[allpan] 代理地址无效（{e}），改走直连");
                builder
            }
        },
        None => builder,
    }
}

/// 跟随代理开关的客户端持有器：国际网盘驱动用。
///
/// 每次请求前调 `client()` 实时探测代理状态：
/// - 有代理 → 返回（按代理地址缓存的）带代理客户端，地址变化时自动重建
/// - 无代理 → 返回直连客户端
///   Clash 开/关在下一次请求立即生效，无需重启应用。
pub struct SwitchingClient {
    direct: Client,
    proxied: Mutex<Option<(String, Client)>>,
    /// Dropbox 网关对 h2 + 默认 TLS 栈组合返回 HTTP 500（pan123/天翼同款
    /// 网关兼容模式），需要强制 HTTP/1.1
    force_http1: bool,
}

impl SwitchingClient {
    pub fn new() -> crate::error::Result<Self> {
        Self::with_http1(false)
    }

    pub fn with_http1(force_http1: bool) -> crate::error::Result<Self> {
        let mut builder = Client::builder().connect_timeout(Duration::from_secs(15));
        if force_http1 {
            builder = builder.http1_only();
        }
        let direct = builder.timeout(Duration::from_secs(60)).build()?;
        Ok(Self { direct, proxied: Mutex::new(None), force_http1 })
    }

    /// 当前应使用的客户端（有代理时带代理，否则直连）
    pub fn client(&self) -> Client {
        match detect() {
            Some(url) => {
                let mut guard = self.proxied.lock().expect("proxied lock");
                // 代理地址变了（如系统代理端口被改）就重建
                if guard.as_ref().map(|(u, _)| u != &url).unwrap_or(true) {
                    let client = match Self::build_proxied(&url, self.force_http1) {
                        Ok(client) => client,
                        Err(e) => {
                            // 构建失败走直连，绝不能 panic——锁中毒会让这个账号永久不可用
                            eprintln!("[allpan] 带代理客户端构建失败（{e}），改走直连");
                            return self.direct.clone();
                        }
                    };
                    *guard = Some((url, client));
                }
                guard.as_ref().expect("just set").1.clone()
            }
            None => self.direct.clone(),
        }
    }

    fn build_proxied(url: &str, force_http1: bool) -> crate::error::Result<Client> {
        let mut builder = Client::builder()
            .proxy(reqwest::Proxy::all(url)?)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60));
        if force_http1 {
            builder = builder.http1_only();
        }
        builder.build().map_err(Into::into)
    }
}

/// 注册表里的静态代理，归一成 "http://host:port" 或 "socks5://host:port"
#[cfg(windows)]
fn registry_proxy() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };

    // const 不能调用运行时函数，UTF-16 字面量直接展开
    // "Software\Microsoft\Windows\CurrentVersion\Internet Settings\0"
    const SUBKEY: &[u16] = &[
        0x0053, 0x006F, 0x0066, 0x0074, 0x0077, 0x0061, 0x0072, 0x0065, 0x005C, 0x004D, 0x0069, 0x0063, 0x0072,
        0x006F, 0x0073, 0x006F, 0x0066, 0x0074, 0x005C, 0x0057, 0x0069, 0x006E, 0x0064, 0x006F, 0x0077, 0x0073,
        0x005C, 0x0043, 0x0075, 0x0072, 0x0072, 0x0065, 0x006E, 0x0074, 0x0056, 0x0065, 0x0072, 0x0073, 0x0069,
        0x006F, 0x006E, 0x005C, 0x0049, 0x006E, 0x0074, 0x0065, 0x0072, 0x006E, 0x0065, 0x0074, 0x0020, 0x0053,
        0x0065, 0x0074, 0x0074, 0x0069, 0x006E, 0x0067, 0x0073, 0x0000,
    ];
    const KEY_ENABLE: &[u16] =
        &[0x0050, 0x0072, 0x006F, 0x0078, 0x0079, 0x0045, 0x006E, 0x0061, 0x0062, 0x006C, 0x0065, 0x0000];
    const KEY_SERVER: &[u16] = &[
        0x0050, 0x0072, 0x006F, 0x0078, 0x0079, 0x0053, 0x0065, 0x0072, 0x0076, 0x0065, 0x0072, 0x0000,
    ];

    let read_value = |name: &[u16], kind: u32| -> Option<Vec<u8>> {
        let mut size: u32 = 0;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                SUBKEY.as_ptr(),
                name.as_ptr(),
                kind | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                SUBKEY.as_ptr(),
                name.as_ptr(),
                kind | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == 0).then(|| buf[..(size as usize).min(buf.len())].to_vec())
    };

    let enabled = read_value(KEY_ENABLE, RRF_RT_REG_DWORD)
        .and_then(|raw| {
            let bytes = [*raw.first()?, *raw.get(1)?, *raw.get(2)?, *raw.get(3)?];
            Some(u32::from_le_bytes(bytes))
        })
        .unwrap_or(0);
    if enabled != 1 {
        return None;
    }
    let server = read_value(KEY_SERVER, RRF_RT_REG_SZ)
        .map(|raw| String::from_utf8_lossy(&raw[..raw.len().saturating_sub(2)]).into_owned())?
        .trim()
        .to_owned();
    if server.is_empty() {
        return None;
    }
    normalize(&server)
}

#[cfg(not(windows))]
fn registry_proxy() -> Option<String> {
    // 非 Windows 平台交给 reqwest 的环境变量系统代理
    None
}

/// 能交给 reqwest::Proxy::all 的合法代理地址（scheme 受限 + host 非空）。
/// 注册表值是用户配置：畸形串若原样放行，Proxy::all 解析失败会把
/// expect 变成 panic + 锁中毒
#[cfg(windows)]
fn valid_proxy_url(s: &str) -> bool {
    const SCHEMES: [&str; 6] =
        ["http://", "https://", "socks4://", "socks4a://", "socks5://", "socks5h://"];
    SCHEMES.iter().any(|p| s.starts_with(p))
        && reqwest::Url::parse(s)
            .map(|u| u.host_str().is_some_and(|h| !h.trim().is_empty()))
            .unwrap_or(false)
}

/// ProxyServer 三种形态归一：
/// "host:port" | "http=..;https=..;socks=.." | 带.scheme 的直接用
#[cfg(windows)]
fn normalize(server: &str) -> Option<String> {
    let server = server.trim();
    if server.contains("://") {
        // 带 scheme 的原样用，但必须合法
        return valid_proxy_url(server).then(|| server.to_owned());
    }
    if server.contains('=') {
        // per-protocol："http=host:port;https=host:port;socks=host:port"
        let mut http = None;
        let mut socks = None;
        for part in server.split(';') {
            let Some((proto, addr)) = part.trim().split_once('=') else { continue };
            match proto.trim().to_lowercase().as_str() {
                "https" | "http" => http = Some(addr.trim().to_owned()),
                "socks" => socks = Some(addr.trim().to_owned()),
                _ => {}
            }
        }
        return http
            .map(|addr| format!("http://{addr}"))
            .or_else(|| socks.map(|addr| format!("socks5://{addr}")))
            .filter(|s| valid_proxy_url(s));
    }
    // 全局形："host:port" 或 "host:port;host:port"（第二个是 https）
    let first = server.split(';').next().unwrap_or(server).trim();
    (!first.is_empty())
        .then(|| format!("http://{first}"))
        .filter(|s| valid_proxy_url(s))
}

/// 兜底探测缓存：(探测时刻, 结果)。TTL 内复用，过期重探——
/// 这样代理开关变化最多延迟 TTL 被感知，而不是钉死在启动时刻
static FALLBACK: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

fn fallback_port() -> Option<String> {
    let cached = {
        let guard = FALLBACK.lock().expect("fallback lock");
        // TTL 内复用上次探测结果。None 同样缓存：直连是常态，不能每个请求都做
        // 6 次阻塞 TCP 探测（否则无代理时每次请求都在全局锁下串行探测一遍）
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < FALLBACK_TTL {
                return cached.clone();
            }
            cached.clone()
        } else {
            None
        }
    };
    // 锁外探测：connect_timeout 是阻塞 syscall，不能攥着全局锁做
    let fresh = probe_ports();
    // 只在结果变化时提示，避免每个 TTL 周期都刷屏
    if fresh.is_some() && fresh != cached {
        let url = fresh.as_deref().expect("checked is_some");
        eprintln!(
            "[allpan] 未检测到系统代理；本机 {url} 有代理服务（常见代理端口），\
             国际网盘请求将自动经由它。设置 ALLPAN_NO_PROXY=1 可关闭此兜底"
        );
    }
    *FALLBACK.lock().expect("fallback lock") = Some((Instant::now(), fresh.clone()));
    fresh
}

fn probe_ports() -> Option<String> {
    for port in FALLBACK_PORTS {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
            return Some(format!("http://127.0.0.1:{port}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn normalize_forms() {
        assert_eq!(normalize("127.0.0.1:7890").as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(
            normalize("http=127.0.0.1:7890;https=127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(normalize("socks=127.0.0.1:7891").as_deref(), Some("socks5://127.0.0.1:7891"));
        assert_eq!(normalize("http://127.0.0.1:7890").as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(normalize(""), None);
        // 畸形串一律判 None，不让它流到 reqwest::Proxy::all 变 panic
        assert_eq!(normalize("ftp://1.2.3.4:8080"), None);
        assert_eq!(normalize("http://"), None);
        assert_eq!(normalize("http://a=b c"), None);
    }
}
