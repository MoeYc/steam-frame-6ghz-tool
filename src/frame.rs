//! Frame SSH operations. Config data is parsed locally and never evaluated as shell code.
use crate::ssh_credentials::{self, SavedPassword, Target};
use crate::windows_process::Process;
use base64::{Engine, engine::general_purpose::{STANDARD, STANDARD_NO_PAD}};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh2::{HashType, KeyboardInteractivePrompt, Prompt, Session};
use std::os::windows::{ffi::OsStringExt, io::AsRawSocket};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, INVALID_HANDLE_VALUE},
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
            ICMP_ECHO_REPLY, IP_ADAPTER_ADDRESSES_LH, IcmpCloseHandle, IcmpCreateFile,
            IcmpSendEcho,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, NI_NAMEREQD, SD_BOTH, SOCKADDR, SOCKADDR_IN, WSADATA, WSACleanup, WSAStartup, getnameinfo, shutdown},
};
use zeroize::{Zeroize, Zeroizing};

const GET_CONFIG: &str = "sudo -S -p '' cat /etc/conf.d/wireless-regdom";
const GET_REGDOM: &str = "sudo -S -p '' sh -c 'iw reg get'";
const REGDOM_VERIFY_WINDOW: Duration = Duration::from_secs(5);
const REGDOM_VERIFY_INTERVAL: Duration = Duration::from_millis(250);
const WATCH_SCRIPT: &str = include_str!("../assets/frame-regdom-watch.py");
const WATCH_UNIT: &str = include_str!("../assets/frame-regdom-watch.service");
const WATCH_SERVICE: &str = "steam-frame-regdom-watch.service";
const WATCH_DIR: &str = "/var/lib/steam-frame-6ghz-tool";
const WATCH_SCRIPT_PATH: &str = "/var/lib/steam-frame-6ghz-tool/regdom-watch.py";
const WATCH_LEGACY_SCRIPT_PATH: &str = "/var/lib/steam-frame-6ghz-tool/regdom-watch.sh";
const WATCH_UNIT_PATH: &str = "/etc/systemd/system/steam-frame-regdom-watch.service";
const WATCH_APPLIED: &str = "/var/lib/steam-frame-6ghz-tool/regdom-watch.applied";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
// libssh2 rejects packets >= MAX_SSH_PACKET_LEN - 256. An exec request
// adds 10 bytes of channel fields, "exec" and the command length prefix.
const SSH_EXEC_MAX_BYTES: usize = 35_000 - 256 - (10 + 4 + 4) - 1;
const COMMAND_OUTPUT_LIMIT: usize = 64 * 1024;
const WATCH_LOG_EXPORT_LIMIT: usize = 516 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    pub base: u32,
    pub prefix: u8,
    local: Ipv4Addr,
}
impl Network {
    pub fn host_count(self) -> u64 {
        (1u64 << (32 - self.prefix)) - 2
    }
    pub fn contains(self, ip: Ipv4Addr) -> bool {
        let mask = u32::MAX << (32 - self.prefix);
        (u32::from(ip) & mask) == self.base
    }
    fn host(self, index: u64) -> Ipv4Addr {
        Ipv4Addr::from(self.base + index as u32 + 1)
    }
}

pub fn networks() -> Result<Vec<Network>, String> {
    let mut bytes = vec![0u64; 2048]; // 16 KiB, aligned for IP_ADAPTER_ADDRESSES_LH.
    let mut size = (bytes.len() * 8) as u32;
    let mut result = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            0,
            std::ptr::null(),
            bytes.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if result == ERROR_BUFFER_OVERFLOW {
        bytes.resize((size as usize).div_ceil(8), 0);
        result = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                0,
                std::ptr::null(),
                bytes.as_mut_ptr().cast(),
                &mut size,
            )
        };
    }
    if result != 0 {
        return Err(format!("读取本机网段失败：Windows 错误 {result}"));
    }
    let mut found = vec![];
    let mut adapter = bytes.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !adapter.is_null() {
        let a = unsafe { &*adapter };
        let description = if a.Description.is_null() {
            String::new()
        } else {
            let mut len = 0;
            while unsafe { *a.Description.add(len) } != 0 {
                len += 1;
            }
            std::ffi::OsString::from_wide(unsafe { std::slice::from_raw_parts(a.Description, len) })
                .to_string_lossy()
                .into_owned()
        };
        if a.OperStatus == IfOperStatusUp
            && matches!(a.IfType, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
            && !virtual_adapter(&description)
        {
            let mut item = a.FirstUnicastAddress;
            while !item.is_null() {
                let u = unsafe { &*item };
                if !u.Address.lpSockaddr.is_null()
                    && unsafe { (*u.Address.lpSockaddr).sa_family } == AF_INET
                {
                    let sin = unsafe { &*(u.Address.lpSockaddr as *const SOCKADDR_IN) };
                    let ip = Ipv4Addr::from(u32::from_be(unsafe { sin.sin_addr.S_un.S_addr }));
                    let prefix = u.OnLinkPrefixLength;
                    if ip.is_private() && (8..=30).contains(&prefix) {
                        let base = u32::from(ip) & (u32::MAX << (32 - prefix));
                        let net = Network { base, prefix, local: ip };
                        if !found.iter().any(|other: &Network| other.base == base && other.prefix == prefix) {
                            found.push(net);
                        }
                    }
                }
                item = u.Next;
            }
        }
        adapter = a.Next;
    }
    Ok(found)
}
fn virtual_adapter(description: &str) -> bool {
    // ponytail: name-based filter; replace with an adapter capability query if virtual NIC naming becomes inconsistent.
    let name = description.to_ascii_lowercase();
    ["virtual", "hyper-v", "wsl", "tunnel", "tap", "vpn"]
        .iter()
        .any(|word| name.contains(word))
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub ip: Ipv4Addr,
    pub ssh_open: bool,
}
pub struct Scan {
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<AtomicU64>,
    pub done: Arc<AtomicBool>,
    pub timed_out: Arc<AtomicBool>,
    pub error: Arc<OnceLock<String>>,
    pub truncated: bool,
    pub total: u64,
    pub results: mpsc::Receiver<Candidate>,
}
impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub const MAX_SCAN_HOSTS: usize = 4096;
const SCAN_WORKERS: usize = 24;
const REVERSE_DNS_WORKERS: usize = 24;
const SCAN_TIMEOUT: Duration = Duration::from_secs(75);
// Windows DNS can retry through 8 seconds and wait up to 10 seconds. Leave
// that budget for the two named lookups. PTR lookups share the scan deadline
// across potentially thousands of addresses, so each gets a shorter budget.
const DIRECT_DNS_TIMEOUT: Duration = Duration::from_secs(12);
const REVERSE_DNS_TIMEOUT: Duration = Duration::from_secs(2);
const DIRECT_LIMIT: usize = 16;
static SCAN_RUNNING: AtomicBool = AtomicBool::new(false);

struct ScanSlot(Arc<AtomicBool>);
impl Drop for ScanSlot {
    fn drop(&mut self) {
        SCAN_RUNNING.store(false, Ordering::Release);
        self.0.store(true, Ordering::Release);
    }
}

pub fn is_frame_name(name: &str) -> bool {
    name.trim_end_matches('.')
        .split('.')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("frame"))
}
fn reverse_name(ip: Ipv4Addr) -> Option<String> {
    let mut winsock = WSADATA::default();
    if unsafe { WSAStartup(0x0202, &mut winsock) } != 0 {
        return None;
    }
    let addr = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: 0,
        sin_addr: windows_sys::Win32::Networking::WinSock::IN_ADDR {
            S_un: windows_sys::Win32::Networking::WinSock::IN_ADDR_0 {
                S_addr: u32::from(ip).to_be(),
            },
        },
        sin_zero: [0; 8],
    };
    let mut text = [0u8; 256];
    let rc = unsafe {
        getnameinfo(
            (&addr as *const SOCKADDR_IN).cast::<SOCKADDR>(),
            std::mem::size_of::<SOCKADDR_IN>() as i32,
            text.as_mut_ptr(),
            text.len() as u32,
            std::ptr::null_mut(),
            0,
            NI_NAMEREQD as i32,
        )
    };
    unsafe { WSACleanup(); }
    if rc != 0 {
        return None;
    }
    let end = text.iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&text[..end]).into_owned())
}
#[cfg(test)]
fn ssh_open(ip: Ipv4Addr) -> bool {
    ssh_open_with_timeout(ip, Duration::from_millis(550))
}
fn ssh_open_with_timeout(ip: Ipv4Addr, timeout: Duration) -> bool {
    !timeout.is_zero() && TcpStream::connect_timeout(
        &SocketAddr::new(IpAddr::V4(ip), 22),
        timeout,
    ).is_ok()
}

pub(crate) fn resolver_worker(args: &[String]) -> Result<(), String> {
    match args {
        [name] if matches!(name.as_str(), "frame" | "frame.local") => {
            if let Ok(addresses) = (name.as_str(), 22).to_socket_addrs() {
                for ip in addresses.filter_map(|address| match address.ip() {
                    IpAddr::V4(ip) => Some(ip),
                    _ => None,
                }).take(DIRECT_LIMIT) {
                    println!("{ip}");
                }
            }
        }
        [address] => {
            let ip = address.parse::<Ipv4Addr>().map_err(|e| e.to_string())?;
            if reverse_name(ip).is_some_and(|name| is_frame_name(&name)) {
                println!("frame");
            }
        }
        _ => return Err("解析辅助进程参数无效".into()),
    }
    Ok(())
}

fn resolve(exe: &Path, target: &str, cancelled: impl Fn() -> bool, deadline: Instant) -> Result<Option<String>, String> {
    if cancelled() || Instant::now() >= deadline {
        return Ok(None);
    }
    let process = Process::spawn(exe, &["--frame-resolver", target], &[], false)
        .map_err(|error| format!("无法启动解析辅助进程: {error}"))?;
    let output = match process.wait(deadline, (1024, 1024), cancelled, |_, _| Ok(())) {
        Ok(output) => output,
        Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::TimedOut) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if output.code != 0 {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("解析辅助进程退出码 {}\n{}", output.code, detail.trim()));
    }
    String::from_utf8(output.stdout).map(Some).map_err(|error| error.to_string())
}

struct Icmp(windows_sys::Win32::Foundation::HANDLE);

impl Icmp {
    fn ping(&self, ip: Ipv4Addr, timeout: Duration) -> bool {
        if timeout.is_zero() || self.0.is_null() || self.0 == INVALID_HANDLE_VALUE { return false; }
        let data = [0u8; 1];
        let mut reply = [0u64; 16];
        let count = unsafe { IcmpSendEcho(self.0, u32::from(ip).to_be(), data.as_ptr().cast(), 1,
            std::ptr::null(), reply.as_mut_ptr().cast(), (reply.len() * 8) as u32, (timeout.as_millis() as u32).max(1)) };
        count > 0 && unsafe { (*(reply.as_ptr().cast::<ICMP_ECHO_REPLY>())).Status == 0 }
    }
}

impl Drop for Icmp {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { IcmpCloseHandle(self.0); }
        }
    }
}
fn scan_addresses(nets: &[Network]) -> (Vec<Ipv4Addr>, bool) {
    // Visit each adapter's local /24 first when the full scan could exceed the cap.
    let preferred = nets.iter().map(|net| {
        if net.prefix < 24 {
            Network { base: u32::from(net.local) & 0xffff_ff00, prefix: 24, local: net.local }
        } else {
            *net
        }
    });
    let remaining = nets.iter().copied().filter(|net| net.prefix < 24);
    let mut seen = HashSet::new();
    let mut addresses = Vec::new();
    for net in preferred.chain(remaining) {
        for index in 0..net.host_count() {
            let ip = net.host(index);
            if seen.insert(ip) {
                if addresses.len() == MAX_SCAN_HOSTS {
                    return (addresses, true);
                }
                addresses.push(ip);
            }
        }
    }
    (addresses, false)
}

fn scan_candidates<P>(
    addresses: &[Ipv4Addr],
    progress: &AtomicU64,
    active: impl Fn() -> bool + Sync,
    probe_for_worker: impl Fn() -> P + Sync,
    identify: impl Fn(Candidate) + Sync,
) where
    P: FnMut(Ipv4Addr) -> Option<Candidate>,
{
    let next = AtomicU64::new(0);
    // Each address can enqueue at most once. The address cap bounds this queue even
    // if every DNS worker is busy, and enqueueing never blocks address probes.
    let (queued, pending) = mpsc::channel();
    let pending = Mutex::new(pending);
    let (active, probe_for_worker, next) = (&active, &probe_for_worker, &next);
    thread::scope(|scope| {
        for _ in 0..REVERSE_DNS_WORKERS.min(addresses.len()) {
            scope.spawn(|| {
                while active() {
                    let candidate = pending.lock().unwrap_or_else(|error| error.into_inner()).recv();
                    let Ok(candidate) = candidate else { break; };
                    if active() {
                        identify(candidate);
                        progress.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        for _ in 0..SCAN_WORKERS.min(addresses.len()) {
            let queued = queued.clone();
            scope.spawn(move || {
                let mut probe = probe_for_worker();
                while active() {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&ip) = addresses.get(index as usize) else { break; };
                    if let Some(candidate) = probe(ip) {
                        if queued.send(candidate).is_err() {
                            break;
                        }
                    } else {
                        progress.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        drop(queued);
    });
}

pub fn start_scan(nets: Vec<Network>) -> Result<Scan, String> {
    SCAN_RUNNING.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map_err(|_| "上一轮扫描正在结束，请稍后重试。".to_string())?;
    let done = Arc::new(AtomicBool::new(false));
    let slot = ScanSlot(done.clone());
    let exe = crate::worker_executable().map_err(|e| e.to_string())?;
    let (addresses, truncated) = scan_addresses(&nets);
    let total = addresses.len() as u64;
    let (tx, results) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicU64::new(0));
    let timed_out = Arc::new(AtomicBool::new(false));
    let error = Arc::new(OnceLock::new());
    let scan_error = error.clone();
    let (stop, count, timeout) = (cancel.clone(), progress.clone(), timed_out.clone());
    thread::Builder::new().spawn(move || {
        let deadline = Instant::now() + SCAN_TIMEOUT;
        let cancelled = || stop.load(Ordering::Relaxed) || scan_error.get().is_some();
        let resolve_target = |target: &str, budget| {
            match resolve(&exe, target, cancelled, deadline.min(Instant::now() + budget)) {
                Ok(result) => result,
                Err(error) => {
                    let _ = scan_error.set(error);
                    None
                }
            }
        };
        let remaining = |max: Duration| {
            if cancelled() {
                Duration::ZERO
            } else {
                max.min(deadline.saturating_duration_since(Instant::now()))
            }
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut known = HashSet::new();
                for name in ["frame", "frame.local"] {
                    if let Some(resolved) = resolve_target(name, DIRECT_DNS_TIMEOUT) {
                        for ip in resolved.lines().filter_map(|line| line.parse::<Ipv4Addr>().ok()) {
                            let wait = remaining(Duration::from_millis(550));
                            if wait.is_zero() || known.len() == DIRECT_LIMIT { return; }
                            if nets.iter().any(|net| net.contains(ip)) && known.insert(ip) {
                                let ssh_open = ssh_open_with_timeout(ip, wait);
                                let _ = tx.send(Candidate { ip, ssh_open });
                            }
                        }
                    }
                }
            });
            scan_candidates(
                &addresses,
                &count,
                || !cancelled() && Instant::now() < deadline,
                || {
                    let icmp = Icmp(unsafe { IcmpCreateFile() });
                    move |ip| {
                        let reachable = icmp.ping(ip, remaining(Duration::from_millis(180)));
                        let ssh_open = !reachable && ssh_open_with_timeout(ip, remaining(Duration::from_millis(180)));
                        (reachable || ssh_open).then_some(Candidate { ip, ssh_open })
                    }
                },
                |candidate| {
                    let ip = candidate.ip;
                    if resolve_target(&ip.to_string(), REVERSE_DNS_TIMEOUT).is_some_and(|name| name.trim() == "frame") {
                        let ssh_open = candidate.ssh_open || ssh_open_with_timeout(ip, remaining(Duration::from_millis(550)));
                        let _ = tx.send(Candidate { ip, ssh_open });
                    }
                },
            );
        });
        timeout.store(Instant::now() >= deadline, Ordering::Relaxed);
        drop(slot);
    }).map_err(|e| e.to_string())?;
    Ok(Scan { cancel, progress, done, timed_out, error, truncated, total, results })
}

#[derive(Serialize, Deserialize, Default)]
struct KnownHosts(BTreeMap<String, String>);
fn known_hosts_path() -> Result<PathBuf, String> {
    Ok(crate::paths::user_data_directory()?.join("known-hosts.json"))
}
fn known_hosts(path: &Path) -> Result<KnownHosts, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("已保存的主机密钥记录无效：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(KnownHosts::default()),
        Err(e) => Err(format!("无法读取已保存的主机密钥：{e}")),
    }
}
fn save_host(path: &Path, ip: Ipv4Addr, fingerprint: &str, previous: Option<&str>) -> Result<(), String> {
    let dir = path.parent().unwrap();
    let save_error = |error: std::io::Error| {
        format!("无法保存 SSH 主机密钥: {error}")
    };
    fs::create_dir_all(dir).map_err(save_error)?;
    // Keep the lock on a separate file so it remains held across the atomic replacement.
    let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir.join("known-hosts.lock")).map_err(save_error)?;
    lock.lock().map_err(save_error)?;
    let mut hosts = known_hosts(path)?;
    if !trust_record(&mut hosts, ip, fingerprint, previous)? {
        return Ok(());
    }

    let encoded = serde_json::to_vec_pretty(&hosts).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(save_error)?;
    temp.write_all(&encoded).map_err(save_error)?;
    temp.as_file().sync_all().map_err(save_error)?;
    temp.into_temp_path().persist(path).map_err(|e| save_error(e.error))?;
    Ok(())
}
fn trust_record(hosts: &mut KnownHosts, ip: Ipv4Addr, fingerprint: &str, previous: Option<&str>) -> Result<bool, String> {
    if hosts.0.get(&ip.to_string()).map(String::as_str) != previous {
        return Err("保存的 SSH 主机密钥在确认后发生变化；拒绝发送密码".into());
    }
    if previous == Some(fingerprint) { return Ok(false); }
    hosts.0.insert(ip.to_string(), fingerprint.into());
    Ok(true)
}
fn connect(ip: Ipv4Addr) -> Result<(Session, String), String> {
    connect_ssh(SocketAddr::new(IpAddr::V4(ip), 22))
}

fn connect_ssh(address: SocketAddr) -> Result<(Session, String), String> {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(3))
        .map_err(|e| format!("SSH 连接失败：{e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(8)))
        .map_err(|e| e.to_string())?;
    let mut session = Session::new().map_err(|e| e.to_string())?;
    session.set_tcp_stream(stream);
    session.set_timeout(8000);
    session.handshake().map_err(|e| format!("SSH 握手失败：{e}"))?;
    let hash = session
        .host_key_hash(HashType::Sha256)
        .ok_or("无法读取 SSH 主机密钥")?;
    let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(hash));
    Ok((session, fingerprint))
}
pub struct Probe {
    pub fingerprint: String,
    pub previous: Option<String>,
}
pub fn probe(ip: Ipv4Addr) -> Result<Probe, String> {
    let (_, fingerprint) = connect(ip)?;
    let hosts = known_hosts(&known_hosts_path()?)?;
    Ok(Probe { previous: hosts.0.get(&ip.to_string()).cloned(), fingerprint })
}

pub(crate) fn load_ssh_password(target: Option<Target>) -> io::Result<Option<SavedPassword>> {
    let target = match target {
        Some(target) => target,
        None => match ssh_credentials::last_target()? {
            Some(target) => target,
            None => return Ok(None),
        },
    };
    let path = known_hosts_path().map_err(io::Error::other)?;
    let mut hosts = known_hosts(&path).map_err(io::Error::other)?;
    match hosts.0.remove(&target.ip.to_string()) {
        Some(fingerprint) => ssh_credentials::load(target, fingerprint),
        None => Ok(None),
    }
}

fn authenticate(session: &Session, credentials: &Credentials) -> Result<bool, String> {
    let password_supplied = if session.userauth_password(&credentials.username, &credentials.password).is_ok() {
        true
    } else {
        struct PasswordPrompt<'a> {
            password: &'a str,
            supplied: bool,
        }
        impl KeyboardInteractivePrompt for PasswordPrompt<'_> {
            fn prompt<'a>(&mut self, _: &str, _: &str, prompts: &[Prompt<'a>]) -> Vec<String> {
                if prompts.len() == 1 && !prompts[0].echo {
                    self.supplied = true;
                    vec![self.password.to_string()]
                } else {
                    vec![String::new(); prompts.len()]
                }
            }
        }
        let mut prompt = PasswordPrompt { password: &credentials.password, supplied: false };
        session.userauth_keyboard_interactive(
            &credentials.username,
            &mut prompt,
        ).map_err(|_| "SSH 用户名或密码验证失败".to_string())?;
        prompt.supplied
    };
    if !session.authenticated() {
        return Err("SSH 验证未完成".into());
    }
    Ok(password_supplied)
}

pub struct WatcherDiagnosis {
    pub status: String,
    pub history: String,
    pub live_output: String,
    pub notes: Vec<String>,
    pub complete: bool,
}

pub fn diagnose_watcher(session: &Session, credentials: &Credentials) -> WatcherDiagnosis {
    let independent = watcher_command(session, credentials, &watcher_export(), WATCH_LOG_EXPORT_LIMIT);

    // The journal also contains startup failures and records written while the
    // independent log was unavailable, even if older log files still exist.
    let journal = format!(
        "timeout -k 1s 5s journalctl --no-pager --quiet -b -u {WATCH_SERVICE} -n 60 -o cat | tail -c 49152"
    );
    let journal_command = format!("bash -o pipefail -c {}", shell_quote(&journal));
    let journal = watcher_command(session, credentials, &journal_command, 48 * 1024);

    // Sample the unit after exporting logs. If it restarted during export,
    // evidence from the previous invocation cannot verify the current one.
    let read_status = format!(r#"export PATH=/usr/bin:/bin LC_ALL=C
timeout -k 1s 3s systemctl show --no-pager -p LoadState -p ActiveState -p SubState -p UnitFileState -p Result -p InvocationID -- {WATCH_SERVICE}
printf '\nwatcher-unit-exit=%s\n' "$?"
printf '\n--- iw reg get ---\n'
timeout -k 1s 3s iw reg get
reg_exit=$?
printf '\n--- invocation after iw ---\n'
timeout -k 1s 3s systemctl show -p InvocationID --value -- {WATCH_SERVICE}
test "$?" -eq 0 || printf unknown
exit "$reg_exit""#);
    let live = command(session, &read_status, None, OutputMode::Merged, COMMAND_OUTPUT_LIMIT, &mut |_| {}, None);
    summarize_watcher(independent, journal, live, credentials)
}

fn watcher_log_source(
    result: Result<String, CommandError>,
    name: &str,
    credentials: &Credentials,
    notes: &mut Vec<String>,
) -> Option<String> {
    match result {
        Ok(output) if !output.trim().is_empty() => Some(output),
        Ok(_) => {
            notes.push(format!("{name}没有记录。"));
            None
        }
        Err(error) => {
            notes.push(format!("读取{name}失败：{}", credentials.redact(error.into())));
            None
        }
    }
}

fn summarize_watcher(
    independent: Result<String, CommandError>,
    journal: Result<String, CommandError>,
    live: Result<(i32, String), CommandError>,
    credentials: &Credentials,
) -> WatcherDiagnosis {
    let mut notes = Vec::new();
    let independent = watcher_log_source(independent, "独立自启日志", credentials, &mut notes);
    let journal = watcher_log_source(journal, "本次开机的 SteamOS journal", credentials, &mut notes);
    let logs_complete = independent.is_some() && journal.is_some();
    let mut history = independent.unwrap_or_default();
    if let Some(journal) = journal {
        history.push_str("\n--- 本次开机的 SteamOS journal（最近 60 条，最多 48 KiB）---\n");
        history.push_str(&journal);
    }

    let (exit, output) = match live {
        Ok((exit, output)) => (Some(exit), output),
        Err(error) => {
            notes.push(format!("读取实时状态失败：{}", credentials.redact(error.into())));
            (None, String::new())
        }
    };
    let (unit, regdom) = output.split_once("--- iw reg get ---\n").unwrap_or((&output, ""));
    let (regdom, invocation_after) = regdom.split_once("--- invocation after iw ---\n").unwrap_or((regdom, ""));
    let property = |name| unit.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key == name && !value.is_empty()).then_some(value)
    }).unwrap_or("未知");
    let unit_ok = property("watcher-unit-exit") == "0";
    let load = property("LoadState");
    let active = property("ActiveState");
    let sub = property("SubState");
    let enabled = property("UnitFileState");
    let invocation = property("InvocationID");
    let same_invocation = invocation_after.trim() == invocation;
    let (global, phy) = if exit == Some(0) { regdom_regions(regdom) } else { (None, None) };
    let (phy_name, phy_region) = phy.map_or(("PHY", None), |(name, region)| (name, Some(region)));
    let verdict = if !unit_ok {
        "未能确认自启服务状态。".into()
    } else if load == "not-found" {
        "头显未安装本工具的自启服务。".into()
    } else if active == "failed" {
        "自启服务当前处于失败状态。".into()
    } else if active != "active" || sub != "running" {
        "自启服务当前未处于运行状态。".into()
    } else if !same_invocation {
        "读取期间无法确认服务实例一致，请刷新头显诊断。".into()
    } else {
        watcher_verdict(global, phy_region, watcher_evidence(&history, invocation))
    };
    if unit_ok && load == "loaded" && enabled != "enabled" {
        notes.push("服务开机启用状态未确认，详见开机配置。".into());
    }
    if exit.is_some() && !unit_ok {
        notes.push("读取自启服务状态失败，详见 systemctl 输出。".into());
    }
    if global.is_none() || phy_region.is_none() {
        notes.push("未能完整读取当前区域。".into());
    }
    let status = credentials.redact(format!(
        "{verdict}\n自启状态 {load} / {active} / {sub} · 开机配置 {enabled} · 最近退出结果 {}\n区域 global={}，{phy_name}={}",
        property("Result"), global.unwrap_or("未知"), phy_region.unwrap_or("未知")));
    let live_output = exit.map_or_else(String::new, |code| {
        credentials.redact(format!("iw reg get 退出码 {code}\n{output}"))
    });
    let complete = logs_complete && unit_ok && global.is_some() && phy_region.is_some()
        && (active != "active" || sub != "running" || same_invocation);
    WatcherDiagnosis { status, history: credentials.redact(history), live_output, notes, complete }
}

#[derive(Default)]
struct WatcherEvidence<'a> {
    latest: Option<(&'a str, &'a str)>,
    last_repair: Option<&'a str>,
}

fn watcher_evidence<'a>(history: &'a str, invocation: &str) -> WatcherEvidence<'a> {
    if invocation.len() != 32 || !invocation.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return WatcherEvidence::default();
    }
    // A file and the journal may interleave, and the device wall clock can jump.
    // The sequence number orders evidence within one running service instance.
    let records = history.lines().filter_map(|line| {
        let (prefix, record) = line.split_once("] watcher-v2 ")?;
        let (stamp, level) = prefix.split_once(" [")?;
        if stamp.len() != 20 || !stamp.ends_with('Z') || !matches!(level, "INFO" | "WARN" | "ERROR") {
            return None;
        }
        let (id, record) = record.split_once(' ')?;
        if id != invocation { return None; }
        let (sequence, record) = record.split_once(' ')?;
        let (event, detail) = record.split_once(' ')?;
        if matches!(event, "VERIFIED" | "REPAIRED") {
            let mut fields = detail.split_whitespace();
            if fields.next() != Some("global=US") || !fields.next().is_some_and(|field| {
                field.strip_suffix("=US").is_some_and(is_phy_name)
            }) {
                return None;
            }
        }
        Some((sequence.parse::<u64>().ok()?, event, stamp))
    });
    let mut latest = None;
    let mut last_repair = None;
    for (sequence, event, stamp) in records {
        if latest.is_none_or(|(previous, _, _)| sequence > previous) {
            latest = Some((sequence, event, stamp));
        }
        if event == "REPAIRED" && last_repair.is_none_or(|(previous, _)| sequence > previous) {
            last_repair = Some((sequence, stamp));
        }
    }
    WatcherEvidence {
        latest: latest.map(|(_, event, stamp)| (event, stamp)),
        last_repair: last_repair.map(|(_, stamp)| stamp),
    }
}

fn watcher_verdict(global: Option<&str>, phy_region: Option<&str>, evidence: WatcherEvidence<'_>) -> String {
    let mut verdict = match (global, phy_region, evidence.latest) {
        (Some("US"), Some("US"), Some(("REPAIRED", stamp))) =>
            return format!("本次自启服务已修复并回读 US（{stamp}），当前区域仍为 US。"),
        (Some("US"), Some("US"), Some(("VERIFIED", stamp))) =>
            format!("本次自启服务已回读确认 US（{stamp}），当前区域仍为 US。"),
        (Some("US"), Some("US"), _) => "当前区域为 US，本次自启服务的最新状态缺少成功回读证据。".into(),
        (Some(_), Some(_), _) => "当前全局区域与无线设备区域尚未同时设为 US。".into(),
        _ => "当前区域读取不完整，无法确认自启服务的运行结果。".into(),
    };
    if let Some(stamp) = evidence.last_repair {
        verdict.push_str(&format!("\n本次自启服务最近一次修复并回读确认 US（{stamp}）。"));
    }
    verdict
}

pub struct Credentials {
    pub username: String,
    pub password: String,
    pub sudo_password: String,
}
impl Credentials {
    fn sudo(&self) -> &str {
        if self.sudo_password.is_empty() { &self.password } else { &self.sudo_password }
    }

    fn redact(&self, mut text: String) -> String {
        for secret in [&self.password, &self.sudo_password] {
            if !secret.is_empty() { text = text.replace(secret, "[REDACTED]"); }
        }
        text
    }
}
impl Drop for Credentials {
    fn drop(&mut self) {
        self.password.zeroize();
        self.sudo_password.zeroize();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupResult { AlreadySet, Success, NeedsRestart, Partial, Unconfirmed, Failed }
impl SetupResult {
    pub fn message(self) -> &'static str {
        match self {
            Self::AlreadySet => "头显已是 US，自动维护也已开启。",
            Self::Success => "设置成功；自动维护已开启，请重启头显测试。",
            Self::NeedsRestart => "环境异常，本次设置不保证成功，请重启头显测试",
            Self::Partial => "设置部分完成，请查看日志中的已完成步骤和错误。",
            Self::Unconfirmed => "头显操作结果待确认。",
            Self::Failed => "设置失败，请查看日志。",
        }
    }
}
pub struct Outcome {
    pub result: SetupResult,
    pub error: Option<String>,
}
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Debug)]
pub enum CommandError {
    Failed(String),
    TimedOutBeforeExec,
    Unconfirmed,
}

impl From<CommandError> for String {
    fn from(error: CommandError) -> Self {
        match error {
            CommandError::Failed(message) => message,
            CommandError::TimedOutBeforeExec => "SSH 命令超时，尚未发送给头显。".into(),
            CommandError::Unconfirmed => "SSH 超时或通信中断，远端结果待确认，请在头显上复查后再操作。".into(),
        }
    }
}

struct CommandDeadline {
    expires_at: Instant,
    may_have_run: bool,
}

impl CommandDeadline {
    fn wait<T>(&self, mut operation: impl FnMut() -> io::Result<T>) -> Result<T, CommandError> {
        while Instant::now() < self.expires_at {
            match operation() {
                Ok(value) if Instant::now() < self.expires_at => return Ok(value),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = self.expires_at.saturating_duration_since(Instant::now());
                    thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(_) if self.may_have_run => return Err(CommandError::Unconfirmed),
                Err(error) => return Err(CommandError::Failed(error.to_string())),
            }
        }
        Err(if self.may_have_run {
            CommandError::Unconfirmed
        } else {
            CommandError::TimedOutBeforeExec
        })
    }
}

#[derive(Clone, Copy)]
enum OutputMode {
    Merged,
    Stdout,
}

fn command(
    session: &Session, code: &str, sudo_password: Option<&str>,
    mode: OutputMode,
    limit: usize,
    log: &mut impl FnMut(String),
    expires_at: Option<Instant>,
) -> Result<(i32, String), CommandError> {
    // Log the command header and its results. Embedded scripts are source code, not events.
    let first = code.lines().next().unwrap_or(code);
    let continuation = if first.len() < code.len() { " …" } else { "" };
    log(format!("$ {first}{continuation}"));

    // Use one deadline for the command without changing the session's login timeout.
    let blocking = session.is_blocking();
    session.set_blocking(false);
    let expires_at = expires_at.unwrap_or_else(|| Instant::now() + COMMAND_TIMEOUT);
    let result = command_until(session, code, sudo_password, mode, limit, log, expires_at);
    if matches!(result, Err(CommandError::TimedOutBeforeExec | CommandError::Unconfirmed)) {
        // The session owns this socket. Shut it down so an interrupted channel
        // cannot keep waiting for the peer during session cleanup.
        unsafe { shutdown(session.as_raw_socket() as _, SD_BOTH); }
    }
    session.set_blocking(blocking);
    result
}

fn command_until(
    session: &Session, code: &str, sudo_password: Option<&str>,
    mode: OutputMode,
    limit: usize,
    log: &mut impl FnMut(String),
    expires_at: Instant,
) -> Result<(i32, String), CommandError> {
    let mut deadline = CommandDeadline { expires_at, may_have_run: false };
    let mut channel = deadline.wait(|| session.channel_session().map_err(io::Error::from))?;
    let extended_data = match mode {
        OutputMode::Merged => ssh2::ExtendedData::Merge,
        OutputMode::Stdout => ssh2::ExtendedData::Normal,
    };
    deadline.wait(|| channel.handle_extended_data(extended_data).map_err(io::Error::from))?;
    // The server may act on the exec request before its acknowledgment arrives.
    deadline.may_have_run = true;
    deadline.wait(|| channel.exec(code).map_err(io::Error::from))?;
    if let Some(password) = sudo_password {
        let mut secret = Zeroizing::new(password.as_bytes().to_vec());
        secret.push(b'\n');
        let mut written = 0;
        while written < secret.len() {
            let count = deadline.wait(|| channel.write(&secret[written..]))?;
            if count == 0 {
                return Err(CommandError::Unconfirmed);
            }
            written += count;
        }
    }
    deadline.wait(|| channel.send_eof().map_err(io::Error::from))?;
    let mut stderr = channel.stderr();
    let stderr = match mode {
        OutputMode::Merged => None,
        OutputMode::Stdout => Some(&mut stderr as &mut dyn Read),
    };
    let (output, truncated) = read_command_output(&deadline, &mut channel, stderr, limit, log)?;
    deadline.wait(|| channel.wait_close().map_err(io::Error::from))?;
    let status = deadline.wait(|| channel.exit_status().map_err(io::Error::from))?;
    let signal = deadline.wait(|| channel.exit_signal().map_err(io::Error::from))?;
    deadline.wait(|| channel.close().map_err(io::Error::from))?;
    if let Some(signal) = signal.exit_signal {
        return Err(CommandError::Failed(format!("头显命令被信号 {signal} 终止，执行结果需复查。")));
    }
    if truncated { log("[输出已截断]".into()); }
    log(format!("[exit {status}]"));
    if truncated {
        return Err(CommandError::Failed("远端输出超过大小上限，未使用不完整结果。".into()));
    }
    let output = String::from_utf8(output)
        .map_err(|_| CommandError::Failed("输出不是有效 UTF-8；未继续处理".into()))?;
    Ok((status, output))
}

fn read_command_output<'a>(
    deadline: &CommandDeadline,
    stdout: &'a mut dyn Read,
    stderr: Option<&'a mut dyn Read>,
    limit: usize,
    log: &mut impl FnMut(String),
) -> Result<(Vec<u8>, bool), CommandError> {
    let mut streams = [(Some(stdout), Vec::new()), (stderr, Vec::new())];
    let mut output = Vec::new();
    let mut buffer = [0u8; 2048];
    let mut remaining = limit;
    let mut truncated = false;
    while streams.iter().any(|(reader, _)| reader.is_some()) {
        // Both streams share a receive window. Poll each before waiting for more data.
        deadline.wait(|| {
            let mut progressed = false;
            for (index, (reader, pending)) in streams.iter_mut().enumerate() {
                let Some(stream) = reader else { continue };
                let count = match stream.read(&mut buffer) {
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => return Err(error),
                };
                progressed = true;
                if count == 0 {
                    if !pending.is_empty() { log(String::from_utf8_lossy(pending).into_owned()); }
                    *reader = None;
                    continue;
                }
                let keep = count.min(remaining);
                remaining -= keep;
                truncated |= keep < count;
                if index == 0 { output.extend_from_slice(&buffer[..keep]); }
                pending.extend_from_slice(&buffer[..keep]);
                while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                    log(String::from_utf8_lossy(&pending[..end]).trim_end_matches('\r').to_owned());
                    pending.drain(..=end);
                }
            }
            if progressed { Ok(()) } else { Err(io::ErrorKind::WouldBlock.into()) }
        })?;
    }
    Ok((output, truncated))
}
#[derive(Debug)]
struct ConfigPlan { content: String, changed: bool, abnormal: bool }
fn config_plan(content: Option<&str>) -> Result<ConfigPlan, String> {
    let original = content.unwrap_or("");
    let mut active = None;
    let mut commented_us = None;
    let lines: Vec<_> = original.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let text = line.trim();
        if text.is_empty() { continue; }
        if text.starts_with('#') {
            if text.trim_start_matches('#').trim() == "WIRELESS_REGDOM=\"US\"" { commented_us = Some(index); }
            continue;
        }
        let Some((key, value)) = text.split_once('=') else {
            return Err("配置无法安全解析；未修改。".into());
        };
        if key.trim() != "WIRELESS_REGDOM" {
            return Err("配置包含未知设置；未修改。".into());
        }
        let value = value.trim();
        let value = if value.len() >= 2 && (value.starts_with('"') && value.ends_with('"') || value.starts_with('\'') && value.ends_with('\'')) {
            &value[1..value.len()-1]
        } else { value };
        if value.len() != 2 || !value.bytes().all(|b| b.is_ascii_uppercase()) || active.is_some() {
            return Err("国家码配置无效或存在多条冲突；未修改。".into());
        }
        active = Some((index, value));
    }
    if active.is_some_and(|(_, value)| value == "US") {
        return Ok(ConfigPlan { content: original.into(), changed: false, abnormal: false });
    }
    let replace = active.map(|(index, _)| index).or(commented_us);
    let mut updated = String::new();
    for (index, line) in original.split_inclusive('\n').enumerate() {
        if replace == Some(index) { updated.push_str("WIRELESS_REGDOM=\"US\"\n"); }
        else { updated.push_str(line); }
    }
    if replace.is_none() {
        if !updated.is_empty() && !updated.ends_with('\n') { updated.push('\n'); }
        updated.push_str("WIRELESS_REGDOM=\"US\"\n");
    }
    Ok(ConfigPlan { content: updated, changed: true, abnormal: original.trim().is_empty() })
}
const PREFLIGHT: &str = r#"set -eu
command -v iw
command -v base64
command -v mktemp
test ! -L /etc/conf.d
if test -e /etc/conf.d; then test -d /etc/conf.d; test -w /etc/conf.d; else test -w /etc; fi
test ! -L /etc/conf.d/wireless-regdom
if test -e /etc/conf.d/wireless-regdom; then
  test -f /etc/conf.d/wireless-regdom
  test -r /etc/conf.d/wireless-regdom
  test -w /etc/conf.d/wireless-regdom
fi"#;
fn write_script(before: Option<&str>, after: &str) -> String {
    let guard = if let Some(before) = before {
        let encoded = STANDARD_NO_PAD.encode(before);
        format!("test -f \"$p\"\ntest \"$(base64 < \"$p\" | tr -d '\\n=')\" = {}\nb=$(mktemp \"$p.backup.XXXXXX\")\ncp -p -- \"$p\" \"$b\"\nprintf 'Backup: %s\\n' \"$b\"", shell_quote(&encoded))
    } else {
        "test ! -e \"$p\"\nprintf 'Original file was absent\\n'".into()
    };
    format!(r#"set -eu
p=/etc/conf.d/wireless-regdom
test ! -L /etc/conf.d
test ! -L "$p"
{guard}
mkdir -p /etc/conf.d
tmp=$(mktemp /etc/conf.d/.wireless-regdom.XXXXXX)
trap 'rm -f -- "$tmp"' EXIT
if test -e "$p"; then cp -p -- "$p" "$tmp"; else chmod 644 "$tmp"; fi
printf %s {after} > "$tmp"
mv -f -- "$tmp" "$p"
trap - EXIT"#, after=shell_quote(after))
}
fn reg_is_us(output: &str) -> bool {
    matches!(regdom_regions(output), (Some("US"), Some((_, "US"))))
}

fn is_phy_name(name: &str) -> bool {
    name.strip_prefix("phy#").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn regdom_regions(output: &str) -> (Option<&str>, Option<(&str, &str)>) {
    let mut section = "";
    let mut global = None;
    let mut phys = BTreeMap::new();
    for line in output.lines().map(str::trim) {
        if line == "global" {
            section = line;
        } else if line.starts_with("phy#") {
            let mut fields = line.split_whitespace();
            section = fields.next().unwrap_or_default();
            if is_phy_name(section) {
                phys.insert(section, (fields.any(|field| field == "(self-managed)"), None));
            }
        } else if let Some((country, _)) = line.strip_prefix("country ").and_then(|s| s.split_once(':'))
            && country.len() == 2
            && country.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            if section == "global" {
                global = Some(country);
            } else if let Some((_, region)) = phys.get_mut(section) {
                *region = Some(country);
            }
        }
    }
    // Match the watcher: prefer a single self-managed PHY, or a single
    // reported PHY when there is no self-managed one.
    let has_self_managed = phys.values().any(|&(managed, _)| managed);
    let mut candidates = phys.into_iter().filter(|(_, (managed, _))| !has_self_managed || *managed);
    let phy = match (candidates.next(), candidates.next()) {
        (Some((name, (_, Some(region)))), None) => Some((name, region)),
        _ => None,
    };
    (global, phy)
}
fn confirm_regdom(
    run: &mut impl FnMut(&str, Option<Instant>) -> Result<String, String>,
    window: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + window;
    while Instant::now() < deadline {
        let output = run(GET_REGDOM, Some(deadline))?;
        if reg_is_us(&output) && Instant::now() < deadline {
            return Ok(());
        }
        thread::sleep(REGDOM_VERIFY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    Err("配置已写入，但在复查时限内未确认全局及无线设备区域均为 US".into())
}
fn watcher_content(content: &str) -> String { content.replace("\r\n", "\n") }
fn watcher_hash(content: &str) -> String { format!("{:x}", Sha256::digest(watcher_content(content).as_bytes())) }
fn watcher_version() -> String {
    format!("{}:{}", watcher_hash(WATCH_SCRIPT), watcher_hash(WATCH_UNIT))
}
fn watcher_probe() -> String {
    format!(r#"set -eu
export PATH=/usr/bin:/bin
for cmd in base64 cat chmod cp cut findmnt flock grep install mktemp mv rm rmdir sha256sum stat systemctl timeout tr; do
  if ! command -v "$cmd" >/dev/null; then
    printf 'Required command not available: %s\n' "$cmd" >&2
    exit 1
  fi
done
for executable in /usr/bin/python3 /usr/bin/iw; do
  if ! test -x "$executable"; then
    printf 'Required executable is unavailable: %s\n' "$executable" >&2
    exit 1
  fi
done
test "$(findmnt -T /var -n -o TARGET)" = /var
grep -Fxq '/etc/systemd/system/*.service' /usr/lib/rauc/atomic-update-keep.conf
grep -Fxq '/etc/systemd/system/*.wants/**' /usr/lib/rauc/atomic-update-keep.conf
{directory_guard}
{file_guard}
for file in {script} {legacy} {unit}; do
  require_managed_file "$file"
done
if test -d {dir}/logs && test ! -e {legacy} &&
  test ! -L {applied} && test -f {applied} && test "$(cat {applied})" = {version} &&
  test -e {script} && test -e {unit} && test "$(sha256sum {script} | cut -d ' ' -f1)" = {script_hash} &&
  test "$(sha256sum {unit} | cut -d ' ' -f1)" = {unit_hash} &&
  systemctl is-enabled --quiet {service} && systemctl is-active --quiet {service}; then
  printf ready
else
  printf install
fi"#,
        script = shell_quote(WATCH_SCRIPT_PATH), unit = shell_quote(WATCH_UNIT_PATH),
        legacy = shell_quote(WATCH_LEGACY_SCRIPT_PATH), file_guard = watcher_file_guard(),
        directory_guard = watcher_directory_guard(), dir = shell_quote(WATCH_DIR),
        applied = shell_quote(WATCH_APPLIED), version = shell_quote(&watcher_version()),
        script_hash = shell_quote(&watcher_hash(WATCH_SCRIPT)),
        unit_hash = shell_quote(&watcher_hash(WATCH_UNIT)), service = WATCH_SERVICE)
}
fn watcher_preflight() -> String {
    format!(r#"set -eu
export PATH=/usr/bin:/bin LC_ALL=C
state=$(sh -c {probe})
if ! manager_version=$(timeout -k 1s 3s systemctl show --no-pager -p Version --value); then
  printf 'Cannot query the systemd service manager.\n' >&2
  exit 1
fi
manager_major=${{manager_version#v}}
manager_major=${{manager_major%%[!0-9]*}}
# Invocation IDs are required by the watcher and were added in systemd 232.
if ! test "$manager_major" -ge 232 2>/dev/null; then
  printf 'The watcher requires systemd 232 or newer (found: %s).\n' "$manager_version" >&2
  exit 1
fi

payload={script_payload}
# Verify the exact source before running its read-only preflight from stdin.
if test "$(printf '%s' "$payload" | base64 -d | sha256sum | cut -d ' ' -f1)" != {script_hash}; then
  printf 'Watcher Python payload did not match its expected digest.\n' >&2
  exit 1
fi
if ! printf '%s' "$payload" | base64 -d | timeout -k 1s 8s /usr/bin/python3 -I -B -u - --check-listener; then
  printf 'The SteamOS environment did not pass the watcher preflight.\n' >&2
  exit 1
fi
printf '%s' "$state""#,
        probe = shell_quote(&watcher_probe()),
        script_payload = shell_quote(&STANDARD.encode(watcher_content(WATCH_SCRIPT))),
        script_hash = shell_quote(&watcher_hash(WATCH_SCRIPT)))
}
fn watcher_install() -> String {
    format!(r#"set -eu
export PATH=/usr/bin:/bin LC_ALL=C
# Use an existing directory so the same lock survives removal of the state directory.
exec 9</var/lib
flock -w 5 -x 9
state=$(sh -c {probe})
if test "$state" = ready; then exit 0; fi

payload={script_payload}
tmp=
new_dir=0
new_logs=0
cleanup_stage() {{
  if test -n "$tmp"; then rm -f -- "$tmp"; fi
  if test "$new_logs" = 1; then rmdir -- {dir}/logs || :; fi
  if test "$new_dir" = 1; then rmdir -- {dir} || :; fi
}}
trap cleanup_stage EXIT
if ! test -d {dir}; then
  install -d -m 755 {dir}
  new_dir=1
fi
if ! test -d {dir}/logs; then
  install -d -m 700 {dir}/logs
  new_logs=1
fi
tmp=$(mktemp {dir}/.regdom-watch.py.XXXXXX)
printf '%s' "$payload" | base64 -d > "$tmp"
if test "$(sha256sum "$tmp" | cut -d ' ' -f1)" != {script_hash}; then
  printf 'Watcher Python upload did not match its expected digest.\n' >&2
  exit 1
fi
# Invalidate the previous confirmation only after preflight and staging have passed.
rm -f -- {applied}
if test ! -e {script} || test "$(sha256sum {script} | cut -d ' ' -f1)" != {script_hash}; then
  if test -e {script}; then
    backup=$(mktemp {script}.backup.XXXXXX)
    cp -p -- {script} "$backup"
    printf 'Backup: %s\n' "$backup"
  fi
  chmod 644 "$tmp"
  mv -f -- "$tmp" {script}
fi
rm -f -- "$tmp"
trap - EXIT
if test ! -e {unit} || test "$(sha256sum {unit} | cut -d ' ' -f1)" != {unit_hash}; then
  if test -e {unit}; then
    backup=$(mktemp {unit}.backup.XXXXXX)
    cp -p -- {unit} "$backup"
    printf 'Backup: %s\n' "$backup"
  fi
  tmp=$(mktemp /etc/systemd/system/.steam-frame-regdom-watch.XXXXXX)
  trap 'rm -f -- "$tmp"' EXIT
  printf %s {unit_content} > "$tmp"
  chmod 644 "$tmp"
  mv -f -- "$tmp" {unit}
  trap - EXIT
fi
test "$(sha256sum {script} | cut -d ' ' -f1)" = {script_hash}
test "$(sha256sum {unit} | cut -d ' ' -f1)" = {unit_hash}
systemctl daemon-reload
systemctl enable {service}
# The restart job waits for READY=1 from the Type=notify service.
systemctl restart {service}
systemctl is-enabled --quiet {service}
systemctl is-active --quiet {service}
# Leave the old entry point available until the Python service is ready.
if test -f {legacy}; then
  backup=$(mktemp {legacy}.backup.XXXXXX)
  if ! mv -f -- {legacy} "$backup"; then
    rm -f -- "$backup"
    exit 1
  fi
  printf 'Backup: %s\n' "$backup"
fi
# Publish the confirmation only after systemd has restarted and verified the service.
tmp=$(mktemp {dir}/.regdom-watch.applied.XXXXXX)
trap 'rm -f -- "$tmp"' EXIT
printf '%s\n' {version} > "$tmp"
mv -f -- "$tmp" {applied}
trap - EXIT
printf 'Automatic regulatory watcher installed and running.'"#,
        script = shell_quote(WATCH_SCRIPT_PATH), unit = shell_quote(WATCH_UNIT_PATH),
        dir = shell_quote(WATCH_DIR),
        probe = shell_quote(&watcher_probe()),
        applied = shell_quote(WATCH_APPLIED), version = shell_quote(&watcher_version()),
        legacy = shell_quote(WATCH_LEGACY_SCRIPT_PATH),
        script_payload = shell_quote(&STANDARD.encode(watcher_content(WATCH_SCRIPT))),
        unit_content = shell_quote(&watcher_content(WATCH_UNIT)),
        script_hash = shell_quote(&watcher_hash(WATCH_SCRIPT)),
        unit_hash = shell_quote(&watcher_hash(WATCH_UNIT)), service = WATCH_SERVICE)
}
fn watcher_directory_guard() -> String {
    format!(r#"dir={dir}
test ! -L "$dir"
if test -e "$dir"; then
  test -d "$dir"
  test "$(stat -c '%u' "$dir")" = 0
  mode=$(stat -c '%a' "$dir")
  test "$((0$mode & 022))" -eq 0
  test ! -L "$dir/logs"
  if test -e "$dir/logs"; then
    test -d "$dir/logs"
    test "$(stat -c '%u:%a' "$dir/logs")" = 0:700
  fi
fi"#, dir = shell_quote(WATCH_DIR))
}

fn watcher_file_guard() -> &'static str {
    r#"require_managed_file() {
  file=$1
  if ! test -e "$file" && ! test -L "$file"; then return 0; fi
  if test -f "$file" && test ! -L "$file" &&
     tr -d '\r' < "$file" | grep -Fxq '# Managed by Steam Frame 6 GHz Tool. Do not edit in place.'; then
    return 0
  fi
  printf 'Refusing to modify an unmanaged file: %s\n' "$file" >&2
  return 1
}"#
}

fn watcher_uninstall() -> String {
    format!(r#"set -eu
export PATH=/usr/bin:/bin LC_ALL=C
service={service}
unit={unit}
script={script}
legacy={legacy}
wants=/etc/systemd/system/multi-user.target.wants
enabled=$wants/$service
exec 9</var/lib
flock -w 5 -x 9
{directory_guard}
test ! -L "$wants"
{file_guard}
for file in "$unit" "$script" "$legacy"; do
  require_managed_file "$file"
done
if test -e "$enabled" || test -L "$enabled"; then
  test -L "$enabled"
  case "$(readlink "$enabled")" in
    "$unit"|"../$service") ;;
    *) printf 'Refusing to remove an unmanaged autostart link: %s\n' "$enabled" >&2; exit 1 ;;
  esac
fi
fragment=$(systemctl show "$service" -p FragmentPath --value)
if test -n "$fragment" && test "$fragment" != "$unit"; then
  printf 'Refusing to stop an unmanaged service: %s\n' "$fragment" >&2
  exit 1
fi
active=$(systemctl show "$service" -p ActiveState --value)
if test "$active" != inactive; then
  systemctl stop "$service"
fi
test "$(systemctl show "$service" -p ActiveState --value)" = inactive
if test -f "$unit"; then systemctl --no-reload disable "$service"; fi
rm -f -- "$enabled" "$unit" "$unit".backup.?????? /etc/systemd/system/.steam-frame-regdom-watch.??????
systemctl daemon-reload
test "$(systemctl show "$service" -p ActiveState --value)" = inactive
test "$(systemctl show "$service" -p LoadState --value)" = not-found
if test -d "$dir"; then
  rm -f -- "$script" "$script".backup.?????? "$dir"/.regdom-watch.py.?????? \
    "$legacy" "$legacy".backup.?????? "$dir"/.regdom-watch.?????? \
    "$dir"/regdom-watch.applied "$dir"/.regdom-watch.applied.?????? \
    "$dir"/regdom-watch.attempts "$dir"/regdom-watch.attempts.lock \
    "$dir"/regdom-watch.attempts.tmp "$dir"/.regdom-watch.attempts.*
  if test -d "$dir/logs"; then
    rm -f -- "$dir"/logs/watcher.log "$dir"/logs/watcher.log.[123]
    rmdir -- "$dir/logs"
  fi
  rmdir -- "$dir"
fi"#, service = shell_quote(WATCH_SERVICE), script = shell_quote(WATCH_SCRIPT_PATH),
        unit = shell_quote(WATCH_UNIT_PATH), legacy = shell_quote(WATCH_LEGACY_SCRIPT_PATH),
        directory_guard = watcher_directory_guard(), file_guard = watcher_file_guard())
}

fn watcher_export() -> String {
    format!(r#"set -eu
exec 9</var/lib
flock -w 5 -s 9
{directory_guard}
logs=$dir/logs
if ! test -d "$logs"; then exit 0; fi
exec 8<"$logs"
# Keep rotation from moving files while producing the export.
flock -w 5 -s 8
for name in watcher.log.3 watcher.log.2 watcher.log.1 watcher.log; do
  file=$logs/$name
  test ! -L "$file"
  if test -e "$file"; then
    test -f "$file"
    printf -- '--- %s ---\n' "$name"
    if test "$(stat -c '%s' "$file")" -gt 131072; then
      printf '[WARN] Oversized watcher log; exporting its last 128 KiB.\n'
      tail -c 131072 -- "$file"
    else
      cat -- "$file"
    fi
    printf '\n'
  fi
done"#, directory_guard = watcher_directory_guard())
}

fn watcher_command(session: &Session, credentials: &Credentials, script: &str, limit: usize) -> Result<String, CommandError> {
    let code = format!("sudo -S -p '' sh -c {}", shell_quote(script));
    let (status, output) = command(session, &code, Some(credentials.sudo()), OutputMode::Merged, limit, &mut |_| {}, None)?;
    if status != 0 {
        let output = credentials.redact(output);
        let detail = output.trim();
        return Err(CommandError::Failed(if detail.is_empty() { format!("头显命令失败 (exit {status})") }
            else { format!("头显命令失败 (exit {status})\n{detail}") }));
    }
    Ok(output)
}
fn setup(run: &mut impl FnMut(&str, Option<Instant>) -> Result<String, String>, changed: &mut bool, abnormal: &mut bool) -> Result<(), String> {
    let mut state = run(&format!("sudo -S -p '' sh -c {}", shell_quote(&watcher_preflight())), None)?;
    if !matches!(state.as_str(), "ready" | "install") {
        return Err("自动维护状态无法确认；未安装。".into());
    }
    apply_settings(run, changed, abnormal)?;
    // The installer probes again under its lock. Recheck here when setup
    // might otherwise skip installation based on the earlier state.
    if state == "ready" {
        state = run(&format!("sudo -S -p '' sh -c {}", shell_quote(&watcher_probe())), None)?;
    }
    match state.as_str() {
        "ready" => Ok(()),
        "install" => {
            *changed = true;
            run(&format!("sudo -S -p '' sh -c {}", shell_quote(&watcher_install())), None)?;
            Ok(())
        }
        _ => Err("自动维护状态无法确认；未安装。".into()),
    }
}
fn apply_settings(execute: &mut impl FnMut(&str, Option<Instant>) -> Result<String, String>, changed: &mut bool, abnormal: &mut bool) -> Result<(), String> {
        let mut run = |code: &str| execute(code, None);
        run("sudo -S -p '' true")?;
        run(&format!("sudo -S -p '' sh -c {}", shell_quote(PREFLIGHT)))?;
        let exists = run("sudo -S -p '' sh -c 'if test -e /etc/conf.d/wireless-regdom; then printf present; else printf absent; fi'")?;
        let before = if exists == "present" { Some(run(GET_CONFIG)?) } else if exists == "absent" { None } else { return Err("Unexpected configuration probe response".into()); };
        let plan = config_plan(before.as_deref())?;
        *abnormal = plan.abnormal;
        if !plan.changed && reg_is_us(&run(GET_REGDOM)?) { return Ok(()); }
        let write_command = if plan.changed {
            let script = write_script(before.as_deref(), &plan.content);
            let code = format!("sudo -S -p '' sh -c {}", shell_quote(&script));
            if code.len() > SSH_EXEC_MAX_BYTES {
                return Err("头显配置过大，写入命令超过 SSH 长度限制，未修改头显设置。".into());
            }
            if code.contains('\0') {
                return Err("头显配置包含空字节，未修改头显设置。".into());
            }
            Some(code)
        } else {
            None
        };
        // From this point a disconnect may leave a runtime change, even if no reply arrives.
        *changed = true;
        run("sudo -S -p '' sh -c 'iw reg set US'")?;
        if let Some(code) = write_command {
            run(&code)?;
        }
        let after = run(GET_CONFIG)?;
        if after != plan.content { return Err("配置写入复查失败".into()); }
        confirm_regdom(execute, REGDOM_VERIFY_WINDOW)
}
pub(crate) enum HostTrust<'a> {
    Confirmed { expected: &'a str, previous: Option<&'a str> },
    PreviouslyTrusted,
}

pub(crate) fn login(
    ip: Ipv4Addr, trust: HostTrust<'_>, credentials: &Credentials, saved_fingerprint: Option<&str>,
) -> Result<(Session, Option<String>), String> {
    let (session, fingerprint) = connect(ip)?;
    let path = known_hosts_path()?;
    match trust {
        HostTrust::Confirmed { expected, previous } => {
            if fingerprint != expected {
                return Err("SSH 主机密钥在确认后发生变化；拒绝发送密码".into());
            }
            if saved_fingerprint.is_some_and(|saved| saved != fingerprint) {
                return Err("SSH 主机指纹已更改，请重新输入密码并核对指纹。".into());
            }
            save_host(&path, ip, expected, previous)?;
        }
        HostTrust::PreviouslyTrusted => {
            match known_hosts(&path)?.0.get(&ip.to_string()) {
                Some(saved) if saved == &fingerprint && saved_fingerprint.is_none_or(|key| key == fingerprint) => {}
                Some(_) => return Err("SSH 主机密钥已变化；拒绝发送密码".into()),
                None => return Err("请先信任此头显的 SSH 主机指纹，再导出头显日志。".into()),
            }
        }
    }
    let password_supplied = authenticate(&session, credentials)?;
    Ok((session, password_supplied.then_some(fingerprint)))
}

pub fn uninstall(session: &Session, credentials: &Credentials) -> Result<(), CommandError> {
    watcher_command(session, credentials, &watcher_uninstall(), COMMAND_OUTPUT_LIMIT)?;
    Ok(())
}

pub fn execute(session: Result<Session, String>, credentials: &Credentials, mut emit: impl FnMut(String)) -> Outcome {
    // Redact complete lines, including secrets split across SSH read chunks.
    let mut log = |line| emit(credentials.redact(line));
    let mut changed = false;
    let mut abnormal = false;
    let mut unconfirmed = false;
    let result = (|| -> Result<(), String> {
        let session = session?;

        log("SSH 登录成功；检查环境…".into());
        let mut run = |code: &str, deadline| -> Result<String, String> {
            let (status, output) = command(&session, code, Some(credentials.sudo()), OutputMode::Stdout, COMMAND_OUTPUT_LIMIT, &mut log, deadline)
                .map_err(|error| {
                    unconfirmed = matches!(error, CommandError::Unconfirmed);
                    String::from(error)
                })?;
            if status != 0 { return Err(format!("远端命令失败，请查看日志 (exit {status})")); }
            Ok(output)
        };
        setup(&mut run, &mut changed, &mut abnormal)
    })();
    let status = match &result {
        Ok(()) if !changed => SetupResult::AlreadySet,
        Ok(()) if abnormal => SetupResult::NeedsRestart,
        Ok(()) => SetupResult::Success,
        Err(_) if unconfirmed => SetupResult::Unconfirmed,
        Err(_) if changed => SetupResult::Partial,
        Err(_) => SetupResult::Failed,
    };
    if let Err(error) = &result { log(format!("[ERROR] {error}")); }
    log(status.message().into());
    Outcome { result: status, error: result.err() }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_resolver_executable_is_a_scan_error() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("missing-resolver.exe");
        let deadline = Instant::now() + Duration::from_secs(3);
        let error = resolve(&exe, "frame", || false, deadline).unwrap_err();
        assert!(error.contains("无法启动解析辅助进程"));
        assert_eq!(resolve(&exe, "frame", || true, deadline).unwrap(), None);
    }

    #[test]
    fn address_probes_continue_while_all_reverse_dns_workers_are_blocked() {
        let addresses = (1..=(REVERSE_DNS_WORKERS + SCAN_WORKERS + 1) as u32)
            .map(|index| Ipv4Addr::from(0xc0000200 + index))
            .collect::<Vec<_>>();
        let progress = AtomicU64::new(0);
        let (probed, probe_events) = mpsc::channel();
        let (resolving, resolve_events) = mpsc::channel();
        let released = Mutex::new(false);
        let release = std::sync::Condvar::new();
        let wait = Duration::from_secs(5);
        thread::scope(|scope| {
            scope.spawn(|| scan_candidates(
                &addresses,
                &progress,
                || true,
                || |ip| {
                    probed.send(ip).unwrap();
                    Some(Candidate { ip, ssh_open: false })
                },
                |_| {
                    resolving.send(()).unwrap();
                    let _released = release.wait_while(released.lock().unwrap(), |released| !*released).unwrap();
                },
            ));
            let all_resolvers_blocked = (0..REVERSE_DNS_WORKERS).all(|_| resolve_events.recv_timeout(wait).is_ok());
            let all_addresses_probed = (0..addresses.len()).all(|_| probe_events.recv_timeout(wait).is_ok());
            *released.lock().unwrap() = true;
            release.notify_all();
            assert!(all_resolvers_blocked);
            assert!(all_addresses_probed);
        });
        assert_eq!(progress.load(Ordering::Relaxed), addresses.len() as u64);
    }

    #[test]
    fn scan_caps_a_large_subnet_and_prioritizes_local_addresses() {
        let local = Ipv4Addr::new(10, 42, 17, 99);
        let broad = Network { base: u32::from(Ipv4Addr::new(10, 0, 0, 0)), prefix: 8, local };
        let narrow = Network { base: u32::from(Ipv4Addr::new(10, 42, 17, 0)), prefix: 24, local };
        let other = Network { base: u32::from(Ipv4Addr::new(192, 168, 2, 0)), prefix: 24, local: Ipv4Addr::new(192, 168, 2, 7) };
        let (addresses, truncated) = scan_addresses(&[broad, narrow, other]);
        assert!(truncated);
        assert_eq!(addresses.len(), MAX_SCAN_HOSTS);
        assert_eq!(addresses[0], Ipv4Addr::new(10, 42, 17, 1));
        assert_eq!(addresses[254], Ipv4Addr::new(192, 168, 2, 1));
        assert_eq!(addresses.iter().copied().collect::<HashSet<_>>().len(), MAX_SCAN_HOSTS);
        assert_eq!(scan_addresses(&[narrow, narrow]), (addresses[..254].to_vec(), false));
    }
    #[test]
    fn failed_host_key_replace_keeps_the_previous_record() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known-hosts.json");
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        let other = Ipv4Addr::new(192, 0, 2, 2);
        save_host(&path, ip, "SHA256:old", None).unwrap();
        save_host(&path, other, "SHA256:other", None).unwrap();
        let before = fs::read(&path).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
            .open(&path).unwrap();
        assert!(save_host(&path, ip, "SHA256:new", Some("SHA256:old")).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        drop(held);

        save_host(&path, ip, "SHA256:new", Some("SHA256:old")).unwrap();
        let hosts = known_hosts(&path).unwrap();
        assert_eq!(hosts.0[&ip.to_string()], "SHA256:new");
        assert_eq!(hosts.0[&other.to_string()], "SHA256:other");
    }

    #[test]
    fn retrust_replaces_only_the_confirmed_host_key() {
        let ip: Ipv4Addr = "192.0.2.1".parse().unwrap();
        let other: Ipv4Addr = "192.0.2.2".parse().unwrap();
        let mut hosts = KnownHosts::default();
        assert!(trust_record(&mut hosts, ip, "SHA256:old", None).unwrap());
        assert!(trust_record(&mut hosts, other, "SHA256:other", None).unwrap());
        assert!(!trust_record(&mut hosts, ip, "SHA256:old", Some("SHA256:old")).unwrap());
        assert!(trust_record(&mut hosts, ip, "SHA256:new", None).is_err());
        assert!(trust_record(&mut hosts, ip, "SHA256:new", Some("SHA256:wrong")).is_err());
        assert_eq!(hosts.0[&ip.to_string()], "SHA256:old");
        assert!(trust_record(&mut hosts, ip, "SHA256:new", Some("SHA256:old")).unwrap());
        assert_eq!(hosts.0[&ip.to_string()], "SHA256:new");
        assert_eq!(hosts.0[&other.to_string()], "SHA256:other");
        assert!(trust_record(&mut hosts, ip, "SHA256:third", Some("SHA256:old")).is_err());
    }
    #[test]
    fn discovery_filters_exact_hostname_and_config_is_strict() {
        assert!(virtual_adapter("Hyper-V Virtual Ethernet Adapter"));
        assert!(!virtual_adapter(
            "MediaTek Wi-Fi 7 MT7925 Wireless LAN Card"
        ));
        assert!(is_frame_name("frame.local"));
        assert!(is_frame_name("FRAME"));
        assert!(!is_frame_name("frame-other.local"));
        assert!(!config_plan(Some("WIRELESS_REGDOM=\"US\"\n")).unwrap().changed);
        assert!(reg_is_us(
            "global\ncountry US: DFS-FCC\nphy#0 (self-managed)\ncountry US: DFS-FCC"
        ));
        assert!(!reg_is_us(
            "global\ncountry US: DFS-FCC\nphy#0 (self-managed)\ncountry CN: DFS-UNKNOWN"
        ));
    }
    #[test]
    fn regdom_selects_the_current_phy_by_header() {
        for (phys, selected) in [
            ("phy#12\ncountry US:", Some(("phy#12", "US"))),
            ("phy#0\ncountry CN:\nphy#12 (self-managed)\ncountry US:", Some(("phy#12", "US"))),
            ("phy#12 (self-managed)\ncountry CN:\nphy#0\ncountry US:", Some(("phy#12", "CN"))),
            ("phy#0\ncountry US:\nphy#12\ncountry US:", None),
            ("phy#0 (self-managed)\ncountry US:\nphy#12 (self-managed)", None),
            ("phy#0\ncountry US:\nphy#12 (self-managed)", None),
            ("phy#abc\ncountry US:", None),
        ] {
            let output = format!("global\ncountry US:\n{phys}");
            assert_eq!(regdom_regions(&output), (Some("US"), selected));
        }
    }
    #[test]
    fn config_plans_preserve_comments_and_reject_ambiguity() {
        for value in [None, Some(""), Some(" \n")] {
            let plan = config_plan(value).unwrap();
            assert!(plan.abnormal && plan.changed);
            assert!(plan.content.contains("WIRELESS_REGDOM=\"US\""));
        }
        for text in ["WIRELESS_REGDOM='CN'\n", "#WIRELESS_REGDOM=\"US\"\n", "# comments\n"] {
            let plan = config_plan(Some(text)).unwrap();
            assert!(plan.changed && !plan.abnormal);
            assert!(!config_plan(Some(&plan.content)).unwrap().changed);
        }
        for text in ["WIRELESS_REGDOM=\"US\"\nWIRELESS_REGDOM=\"CN\"", "echo bad", "WIRELESS_REGDOM=$(id)"] {
            assert!(config_plan(Some(text)).is_err());
        }
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        let script = write_script(Some("# old\n"), "WIRELESS_REGDOM=\"US\"\n");
        assert!(script.find("cp -p").unwrap() < script.find("mv -f").unwrap());
        assert!(script.contains("set -eu"));
        assert!(write_script(None, "x").contains("Original file was absent"));
    }

    #[test]
    fn oversized_config_stops_before_runtime_or_file_changes() {
        for comment in ["#".repeat(16_383), format!("#{}", "'".repeat(2_500))] {
            let original = format!("{comment}\nWIRELESS_REGDOM=\"CN\"\n");
            let mut changed = false;
            let mut abnormal = false;
            let error = apply_settings(&mut |code, _| {
                match code {
                    "sudo -S -p '' true" => Ok(String::new()),
                    _ if code.contains(PREFLIGHT) => Ok(String::new()),
                    _ if code.contains("printf present") => Ok("present".into()),
                    GET_CONFIG => Ok(original.clone()),
                    _ => panic!("unexpected command after config read"),
                }
            }, &mut changed, &mut abnormal).unwrap_err();
            assert!(error.contains("过大"));
            assert!(!changed);
        }
    }

    #[test]
    fn setup_failures_stop_and_classify_changes() {
        let original = "WIRELESS_REGDOM=\"CN\"\n";
        let updated = "WIRELESS_REGDOM=\"US\"\n";
        // sudo, environment, existence, read, runtime, write/backup, readback, regulatory state
        for fail in 0..8 {
            let mut step = 0;
            let mut changed = false;
            let mut abnormal = false;
            let result = apply_settings(&mut |_, _| {
                let current = step;
                step += 1;
                if current == fail { return Err("injected failure".into()); }
                Ok(match current {
                    2 => "present", 3 => original, 6 => updated,
                    7 => "global\ncountry US:\nphy#0\ncountry US:", _ => "",
                }.into())
            }, &mut changed, &mut abnormal);
            assert!(result.is_err());
            assert_eq!(step, fail + 1);
            assert_eq!(changed, fail >= 4);
        }
        for (before, abnormal_expected) in [(None, true), (Some(""), true), (Some(updated), false)] {
            let mut reads = 0;
            let mut writes = 0;
            let mut runtime_sets = 0;
            let mut changed = false;
            let mut abnormal = false;
            apply_settings(&mut |code, _| {
                if code.contains("printf present") { return Ok(if before.is_some() { "present" } else { "absent" }.into()); }
                if code == GET_CONFIG {
                    reads += 1;
                    return Ok(if reads == 1 { before.unwrap_or(updated) } else { updated }.into());
                }
                if code.contains("mv -f") { writes += 1; }
                if code.contains("iw reg set US") { runtime_sets += 1; }
                if code.contains("iw reg get") { return Ok("global\ncountry US:\nphy#0\ncountry US:".into()); }
                Ok(String::new())
            }, &mut changed, &mut abnormal).unwrap();
            assert_eq!(abnormal, abnormal_expected);
            assert_eq!(writes, usize::from(before != Some(updated)));
            assert_eq!(runtime_sets, usize::from(before != Some(updated)));
            assert_eq!(changed, before != Some(updated));
        }
        let mut runtime_sets = 0;
        let mut changed = false;
        let mut abnormal = false;
        apply_settings(&mut |code, _| {
            if code.contains("printf present") { return Ok("present".into()); }
            if code == GET_CONFIG { return Ok(updated.into()); }
            if code.contains("iw reg set US") { runtime_sets += 1; }
            if code.contains("iw reg get") {
                return Ok(if runtime_sets == 0 { "global\ncountry CN:\nphy#0\ncountry CN:" } else { "global\ncountry US:\nphy#0\ncountry US:" }.into());
            }
            Ok(String::new())
        }, &mut changed, &mut abnormal).unwrap();
        assert_eq!(runtime_sets, 1);
        assert!(changed);
    }
    #[test]
    fn setup_checks_watcher_before_writes_and_waits_for_the_current_phy() {
        let mut changed = false;
        let mut abnormal = false;
        let mut writes = 0;
        let mut sets = 0;
        let mut polls = 0;
        let mut installs = 0;
        let mut preflights = 0;
        let mut verification_deadline = None;
        let mut run = |code: &str, deadline: Option<Instant>| {
            if code == GET_REGDOM {
                let end = deadline.expect("readback must be bounded");
                assert_eq!(*verification_deadline.get_or_insert(end), end);
            } else {
                assert!(deadline.is_none());
            }
            Ok(match code {
                GET_CONFIG => "WIRELESS_REGDOM=\"US\"\n",
                "sudo -S -p '' sh -c 'iw reg set US'" => {
                    assert_eq!(preflights, 1);
                    sets += 1;
                    ""
                }
                GET_REGDOM => {
                    polls += 1;
                    if polls == 1 {
                        "global\ncountry US:\nphy#1 (self-managed)\ncountry CN:"
                    } else {
                        "global\ncountry US:\nphy#12 (self-managed)\ncountry US:"
                    }
                }
                // An absent config takes the path that writes it before checking the live state.
                _ if code.contains("printf present") => "absent",
                _ if code.contains("p=/etc/conf.d/wireless-regdom") => {
                    assert_eq!(preflights, 1);
                    writes += 1;
                    ""
                }
                _ if code.contains("systemctl restart") => {
                    assert_eq!(polls, 2);
                    installs += 1;
                    ""
                }
                _ if code.contains("--check-listener") => {
                    assert_eq!((sets, writes, polls, installs), (0, 0, 0, 0));
                    preflights += 1;
                    "install"
                }
                _ => "",
            }.into())
        };
        setup(&mut run, &mut changed, &mut abnormal).unwrap();
        assert_eq!((sets, writes, polls, installs), (1, 1, 2, 1));
    }

    #[test]
    fn setup_stops_on_watcher_preflight_failure_before_any_write() {
        let mut changed = false;
        let mut abnormal = false;
        let mut calls = 0;
        let error = setup(&mut |code, _| {
            assert!(code.contains("--check-listener"));
            calls += 1;
            Err("incompatible SteamOS environment".into())
        }, &mut changed, &mut abnormal).unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error, "incompatible SteamOS environment");
        assert!(!changed && !abnormal);
    }

    #[test]
    fn regdom_readback_stops_at_the_deadline() {
        let error = confirm_regdom(&mut |_, _| panic!("expired before polling"), Duration::ZERO).unwrap_err();
        assert!(error.contains("复查时限内"));

        let error = confirm_regdom(&mut |code, deadline| {
            assert_eq!(code, GET_REGDOM);
            thread::sleep(deadline.unwrap().saturating_duration_since(Instant::now()) + Duration::from_millis(1));
            Ok("global\ncountry US:\nphy#0\ncountry US:".into())
        }, Duration::from_millis(5)).unwrap_err();
        assert!(error.contains("复查时限内"));
    }

    #[test]
    fn automatic_watcher_is_idempotent_and_reports_install_failures() {
        for (state, final_state) in [("ready", "ready"), ("ready", "install"), ("install", "install")] {
            let mut changed = false;
            let mut abnormal = false;
            let result = setup(&mut |code, _| {
                match code {
                    GET_CONFIG => Ok("WIRELESS_REGDOM=\"US\"\n".into()),
                    GET_REGDOM => Ok("global\ncountry US:\nphy#1\ncountry US:".into()),
                    "sudo -S -p '' true" => Ok(String::new()),
                    _ if code.contains(PREFLIGHT) => Ok(String::new()),
                    _ if code.contains("printf present") => Ok("present".into()),
                    _ if code.contains("--check-listener") => Ok(state.into()),
                    _ if code.contains("systemctl restart") => Err("install failed".into()),
                    _ if code.contains("systemctl is-active --quiet") => Ok(final_state.into()),
                    _ => panic!("unexpected setup command: {code}"),
                }
            }, &mut changed, &mut abnormal);
            assert_eq!(result, if final_state == "ready" { Ok(()) } else { Err("install failed".into()) });
            assert_eq!(changed, final_state == "install");
        }
        assert!(watcher_probe().contains("/etc/systemd/system/*.service"));
        assert!(watcher_probe().contains("findmnt flock"));
        assert!(watcher_preflight().contains("--check-listener"));
        assert!(watcher_install().contains("systemctl is-active --quiet"));
        assert!(WATCH_UNIT.contains("Type=notify"));
        assert!(WATCH_SCRIPT.contains("notify_ready()"));
        assert!(WATCH_SCRIPT.contains("WRITE_LIMIT = 3"));
    }

    #[test]
    fn watcher_txt_keeps_startup_failure_and_live_state_when_the_log_is_unavailable() {
        let credentials = Credentials {
            username: "steamos".into(),
            password: "test-secret".into(),
            sudo_password: String::new(),
        };
        let live = concat!(
            "LoadState=loaded\nActiveState=failed\nSubState=failed\nUnitFileState=enabled\n",
            "Result=exit-code\nInvocationID=1234567890abcdef1234567890abcdef\nwatcher-unit-exit=0\n",
            "--- iw reg get ---\nglobal\ncountry US:\nphy#0 (self-managed)\ncountry CN:\n",
            "--- invocation after iw ---\n1234567890abcdef1234567890abcdef\n",
        );
        let snapshot = summarize_watcher(
            Err(CommandError::Failed("cannot open watcher.log test-secret".into())),
            Ok("Failed to start Steam Frame regulatory state watcher.\nwatcher log write failed: disk full\n".into()),
            Ok((0, live.into())),
            &credentials,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("headset.txt");
        assert!(!crate::diagnostics::export_watcher_snapshot(&path, "192.0.2.1", &snapshot).unwrap());
        let text = std::fs::read_to_string(path).unwrap();
        for evidence in [
            "\u{feff}头显 192.0.2.1",
            "自启服务当前处于失败状态",
            "读取独立自启日志失败",
            "Failed to start Steam Frame regulatory state watcher.",
            "watcher log write failed: disk full",
            "区域 global=US，phy#0=CN",
            "Result=exit-code",
            "InvocationID=1234567890abcdef1234567890abcdef",
        ] {
            assert!(text.contains(evidence), "missing evidence: {evidence}");
        }
        assert!(!text.contains("test-secret"));
    }

    #[test]
    fn watcher_report_marks_empty_journal_and_failed_radio_read_as_partial() {
        let credentials = Credentials {
            username: "steamos".into(),
            password: String::new(),
            sudo_password: String::new(),
        };
        let snapshot = summarize_watcher(
            Ok("--- watcher.log ---\nretained history\n".into()),
            Ok(String::new()),
            Ok((1, concat!(
                "LoadState=loaded\nActiveState=inactive\nSubState=dead\nwatcher-unit-exit=0\n",
                "--- iw reg get ---\ncommand failed: No such device\n--- invocation after iw ---\n"
            ).into())),
            &credentials,
        );
        assert!(!snapshot.complete);
        assert!(snapshot.history.contains("retained history"));
        assert!(snapshot.notes.iter().any(|note| note.contains("SteamOS journal没有记录")));
        assert!(snapshot.notes.iter().any(|note| note.contains("未能完整读取当前区域")));
        assert!(snapshot.live_output.contains("iw reg get 退出码 1"));
        assert!(snapshot.live_output.contains("command failed: No such device"));
    }

    #[test]
    fn watcher_diagnosis_uses_latest_evidence_from_current_invocation() {
        let current = "1234567890abcdef1234567890abcdef";
        let old = "99999999999999999999999999999999";
        let history = format!(
            "2026-12-10T00:00:10Z [INFO] watcher-v2 {current} 3 VERIFIED global=US phy#0=US\n\
             2026-12-10T00:00:11Z [INFO] watcher-v2 {old} 20 REPAIRED global=US phy#0=US\n\
             --- journal ---\n\
             2026-12-09T23:59:00Z [WARN] watcher-v2 {current} 4 READ_FAILED timed out\n\
             2026-12-10T00:00:02Z [INFO] watcher-v2 {current} 2 READY listening\n"
        );
        let first = watcher_evidence(history.lines().next().unwrap(), current);
        assert_eq!(first.latest, Some(("VERIFIED", "2026-12-10T00:00:10Z")));
        let evidence = watcher_evidence(&history, current);
        assert_eq!(evidence.latest, Some(("READ_FAILED", "2026-12-09T23:59:00Z")));
        assert_eq!(evidence.last_repair, None);
        assert!(watcher_verdict(Some("US"), Some("US"), evidence).contains("缺少成功回读证据"));
        let unrelated = watcher_evidence(&history, "00000000000000000000000000000000");
        assert_eq!(unrelated.latest, None);
        assert_eq!(unrelated.last_repair, None);

        let repaired = format!("{history}2026-12-10T00:00:21Z [INFO] watcher-v2 {current} 6 REPAIRED global=US phy#12=US\n\
            2026-12-10T00:00:22Z [INFO] watcher-v2 {current} 7 VERIFIED global=US phy#bad=US\n");
        let evidence = watcher_evidence(&repaired, current);
        assert!(watcher_verdict(Some("US"), Some("US"), evidence).contains("已修复"));

        // Sequence order wins even when records interleave or the wall clock jumps.
        let healthy = format!("{repaired}2026-12-10T00:00:12Z [INFO] watcher-v2 {current} 8 VERIFIED global=US phy#12=US\n\
            2026-12-10T00:00:12Z [WARN] watcher log write failed ({current} #8 VERIFIED): disk full\n\
            2026-12-10T00:00:32Z [INFO] watcher-v2 {current} 5 REPAIRED global=US phy#12=US\n");
        let evidence = watcher_evidence(&healthy, current);
        assert_eq!(evidence.latest, Some(("VERIFIED", "2026-12-10T00:00:12Z")));
        assert_eq!(evidence.last_repair, Some("2026-12-10T00:00:21Z"));
        let verdict = watcher_verdict(Some("US"), Some("US"), evidence);
        assert!(verdict.contains("已回读确认 US（2026-12-10T00:00:12Z）"));
        assert!(verdict.contains("最近一次修复并回读确认 US（2026-12-10T00:00:21Z）"));

        let unhealthy = format!("{healthy}2026-12-10T00:00:33Z [WARN] watcher-v2 {current} 9 READ_FAILED timed out");
        let verdict = watcher_verdict(Some("US"), Some("US"), watcher_evidence(&unhealthy, current));
        assert!(verdict.contains("缺少成功回读证据"));
        assert!(verdict.contains("最近一次修复"));
        let verdict = watcher_verdict(Some("US"), Some("CN"), watcher_evidence(&unhealthy, current));
        assert!(verdict.contains("尚未同时"));
        assert!(verdict.contains("最近一次修复"));
        let verdict = watcher_verdict(Some("US"), None, watcher_evidence(&unhealthy, current));
        assert!(verdict.contains("无法确认"));
        assert!(verdict.contains("最近一次修复"));
    }

    #[test]
    fn ssh_disconnect_after_exec_leaves_the_remote_result_unconfirmed() {
        let reset = || Err::<(), _>(io::ErrorKind::ConnectionReset.into());
        let mut deadline = CommandDeadline {
            expires_at: Instant::now() + Duration::from_secs(2),
            may_have_run: false,
        };
        assert!(matches!(deadline.wait(reset), Err(CommandError::Failed(_))));
        deadline.may_have_run = true;
        assert!(matches!(deadline.wait(reset), Err(CommandError::Unconfirmed)));
    }

    #[test]
    fn sudo_notice_is_logged_without_changing_watcher_preflight_stdout() {
        let deadline = CommandDeadline {
            expires_at: Instant::now() + Duration::from_secs(2),
            may_have_run: true,
        };
        let mut stdout = &b"install"[..];
        let mut stderr = &b"We trust you have received the usual lecture.\r\n"[..];
        let mut logs = Vec::new();
        let (output, truncated) = read_command_output(
            &deadline, &mut stdout, Some(&mut stderr), COMMAND_OUTPUT_LIMIT, &mut |line| logs.push(line),
        ).unwrap();
        assert_eq!(output, b"install");
        assert!(!truncated);
        assert_eq!(logs, ["We trust you have received the usual lecture.", "install"]);
    }

    #[test]
    fn ssh_command_retries_would_block_and_classifies_deadline_by_exec_state() {
        let mut deadline = CommandDeadline {
            expires_at: Instant::now(),
            may_have_run: false,
        };
        assert!(matches!(deadline.wait(|| Ok(())), Err(CommandError::TimedOutBeforeExec)));

        deadline.expires_at = Instant::now() + Duration::from_secs(2);
        deadline.may_have_run = true;
        let mut calls = 0;
        let value = deadline.wait(|| {
            calls += 1;
            if calls == 1 { Err(io::ErrorKind::WouldBlock.into()) } else { Ok(42) }
        }).unwrap();
        assert_eq!((value, calls), (42, 2));

        deadline.expires_at = Instant::now() + Duration::from_millis(20);
        assert!(matches!(
            deadline.wait(|| Err::<(), _>(io::ErrorKind::WouldBlock.into())),
            Err(CommandError::Unconfirmed)
        ));
    }
    #[test]
    fn watcher_payload_uses_unix_line_endings_even_from_crlf_assets() {
        let crlf = "# Managed by Steam Frame 6 GHz Tool. Do not edit in place.\r\nset -eu\r\n";
        let normalized = watcher_content(crlf);
        assert_eq!(normalized, crlf.replace("\r\n", "\n"));
        assert!(!normalized.contains('\r'));
        assert_eq!(watcher_hash(crlf), watcher_hash(&normalized));
        assert!(!watcher_content(WATCH_SCRIPT).contains('\r'));
        assert!(!watcher_content(WATCH_UNIT).contains('\r'));
        assert!(watcher_probe().contains("tr -d '\\r'"));
        let preflight = watcher_preflight();
        let install = watcher_install();
        for script in [&preflight, &install] {
            assert!(format!("sudo -S -p '' sh -c {}", shell_quote(script)).len() <= SSH_EXEC_MAX_BYTES);
        }
        let payload = STANDARD.encode(watcher_content(WATCH_SCRIPT));
        assert!(preflight.contains(&shell_quote(&payload)));
        assert!(install.contains(&shell_quote(&payload)));
        let check = preflight.find("/usr/bin/python3 -I -B -u - --check-listener").unwrap();
        assert!(preflight.find("Watcher Python payload did not match").unwrap() < check);
        assert!(!preflight.contains("install -d -m 755"));
        assert!(!preflight.contains("systemctl restart"));
        assert!(WATCH_UNIT.contains(WATCH_SCRIPT_PATH));
        assert!(!install.contains("\r"));
    }
    #[test]
    #[ignore = "Requires the loopback OpenSSH fixture"]
    fn openssh_modern_handshake() {
        let address: SocketAddr = std::env::var("FRAME_SSH_TEST_ADDRESS").unwrap().parse().unwrap();
        assert!(address.ip().is_loopback(), "expected a loopback fixture");
        let (session, fingerprint) = connect_ssh(address).expect("modern SSH handshake");
        assert_eq!(session.methods(ssh2::MethodType::Kex), Some("curve25519-sha256"));
        assert_eq!(session.methods(ssh2::MethodType::HostKey), Some("ssh-ed25519"));
        assert_eq!(fingerprint, std::env::var("FRAME_SSH_TEST_FINGERPRINT").unwrap());
    }

    #[test]
    #[ignore = "Read-only check of local network and optional FRAME_TEST_IP SSH handshake"]
    fn local_network_snapshot() {
        let nets = networks().expect("local IPv4 networks");
        println!("networks={nets:?}");
        if let Ok(ip) = std::env::var("FRAME_TEST_IP") {
            let ip: Ipv4Addr = ip.parse().expect("IPv4");
            println!("frame_ip={ip} ssh_open={}", ssh_open(ip));
            if ssh_open(ip) {
                println!(
                    "fingerprint={}",
                    probe(ip).expect("SSH handshake").fingerprint
                );
            }
        }
    }
    #[test]
    #[ignore = "Read-only LAN scan, requires FRAME_TEST_IP and STEAM_FRAME_TEST_EXE"]
    fn discovers_frame_without_authentication() {
        let ip: Ipv4Addr = std::env::var("FRAME_TEST_IP")
            .expect("FRAME_TEST_IP")
            .parse()
            .unwrap();
        let scan = start_scan(networks().unwrap()).unwrap();
        let deadline = Instant::now() + SCAN_TIMEOUT + DIRECT_DNS_TIMEOUT;
        let found = std::iter::from_fn(|| {
            scan.results
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
        })
        .any(|candidate| candidate.ip == ip);
        assert!(found, "did not discover frame at {ip}");
    }
}
