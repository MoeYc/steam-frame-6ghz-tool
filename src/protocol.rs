//! Fixed vendor protocol. No arbitrary OIDs or command input.
use std::{thread, time::Duration};

pub type Result<T> = std::result::Result<T, String>;
pub const UNKNOWN_COUNTRY: &str = "未知";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Country,
    Info,
    ManualUs,
    Done,
    Output,
}

fn put(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}
fn word(b: &[u8], offset: usize) -> Result<u32> {
    let bytes = b.get(offset..offset + 4).ok_or("响应截断")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

pub fn packet(command: Command) -> Vec<u8> {
    let mut body = Vec::new();
    let oid = match command {
        Command::Country => 0xff81521f,
        Command::Info | Command::ManualUs => {
            for value in [0, 0, if command == Command::ManualUs { 29 } else { 0 }, 3] {
                put(&mut body, value);
            }
            let tokens: &[&[u8]] = if command == Command::ManualUs {
                &[b"67", b"US"]
            } else {
                &[b"echo", b"core", b"6g_info"]
            };
            for token in tokens {
                let end = body.len() + 16;
                body.extend(*token);
                body.resize(end, 0);
            }
            body.resize(336, 0);
            0xff818040
        }
        Command::Done => 0xff818041,
        Command::Output => 0xff818042,
    };
    if body.is_empty() {
        body.resize(300, 0);
    }
    let n = body.len() as u32;
    let mut result = Vec::new();
    for value in [n + 36, 0x814ce000, 4, 1, 7, n + 40, oid, n + 24, n + 24, n] {
        put(&mut result, value);
    }
    result.extend(body);
    result
}

pub fn decode<'a>(request: &[u8], response: &'a [u8], returned: usize) -> Result<&'a [u8]> {
    if response.len() != request.len() || !(40..=response.len()).contains(&returned) {
        return Err("响应长度无效".into());
    }
    if request[..28] != response[..28] || request[36..40] != response[36..40] {
        return Err("响应协议头不匹配".into());
    }
    let written = word(response, 28)? as usize;
    if word(response, 32)? != 0 || written > word(response, 36)? as usize || 40 + written > returned
    {
        return Err("驱动未确认有效响应长度".into());
    }
    Ok(&response[40..40 + written])
}

pub trait Transport {
    fn exchange(&mut self, command: Command) -> Result<Vec<u8>>;

    fn diagnostic_completed(&mut self) -> Result<()> {
        Ok(())
    }
}

pub fn country(t: &mut impl Transport) -> Result<String> {
    let b = t.exchange(Command::Country)?;
    if b == [0, 0] {
        // Observed on real hardware. This is not ASCII "00" or a known region.
        return Ok(UNKNOWN_COUNTRY.into());
    }
    if !known_country(&b) {
        return Err(format!(
            "国家码响应无效：payload_len={}，payload_hex={b:02X?}（预期为两个大写字母或 00）",
            b.len()
        ));
    }
    Ok(String::from_utf8(b).unwrap())
}

fn known_country(bytes: &[u8]) -> bool {
    bytes == b"00" || (bytes.len() == 2 && bytes.iter().all(u8::is_ascii_uppercase))
}

fn done(t: &mut impl Transport) -> Result<bool> {
    let b = t.exchange(Command::Done)?;
    if b.len() != 4 || word(&b, 0)? > 1 {
        return Err("完成标志无效".into());
    }
    Ok(word(&b, 0)? == 1)
}

pub(crate) fn confirm_diagnostic_completion(t: &mut impl Transport) -> Result<bool> {
    let completed = done(t)?;
    if completed {
        t.diagnostic_completed()?;
    }
    Ok(completed)
}

#[derive(Default)]
struct Output {
    sequence: Option<u32>,
    bytes: Vec<u8>,
}
impl Output {
    fn push(&mut self, b: &[u8]) -> Result<bool> {
        let (mode, status, sequence, len) =
            (word(b, 0)?, word(b, 4)?, word(b, 8)?, word(b, 12)? as usize);
        if mode != 0 || ![0, 2].contains(&status) || len > 200 || b.len() != 16 + len {
            return Err("输出块格式无效".into());
        }
        if self.sequence.is_some_and(|s| s != sequence) {
            return Err("输出序列改变：可能有其他诊断程序并发使用".into());
        }
        self.sequence = Some(sequence);
        self.bytes.extend(&b[16..]);
        if let Some(end) = self.bytes.iter().position(|c| *c == 0) {
            self.bytes.truncate(end);
            return Ok(true);
        }
        Ok(status == 0)
    }
}

fn diagnostic(t: &mut impl Transport, command: Command, delay: Duration) -> Result<String> {
    if !matches!(command, Command::Info | Command::ManualUs) {
        return Err("禁止未知命令".into());
    }
    done(t)?; // Consume old shared completion. Never run beside vendor debug tools.
    t.exchange(command)?; // Exactly one submission. No retry on any error below.
    let mut completed = false;
    for _ in 0..20 {
        thread::sleep(delay);
        if confirm_diagnostic_completion(t)? {
            completed = true;
            break;
        }
    }
    if !completed {
        return Err("等待驱动诊断响应超时".into());
    }
    let mut out = Output::default();
    for _ in 0..64 {
        if out.push(&t.exchange(Command::Output)?)? {
            if !out.bytes.is_ascii() {
                return Err("输出含非 ASCII 数据".into());
            }
            return Ok(String::from_utf8(out.bytes).unwrap().replace('\r', ""));
        }
    }
    Err("输出超过限制；没有重发".into())
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct Status {
    pub country: String,
    pub info: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SixGhz {
    Unavailable,
    Available { domain: u8, manual: bool },
}

impl Status {
    fn country_known(&self) -> bool {
        known_country(self.country.as_bytes())
    }

    pub fn six_ghz(&self) -> Option<SixGhz> {
        let mut state = None;
        for line in self.info.lines().map(str::trim) {
            let parsed = if line.strip_prefix("6G NOT Support").is_some_and(|suffix| {
                suffix.is_empty() || suffix.starts_with([' ', '\t', '(', ',', ':'])
            }) {
                SixGhz::Unavailable
            } else if let Some(details) = line.strip_prefix("6G Support (domain:") {
                let (domain, reason) = details.split_once(')')?;
                let domain = domain.trim();
                if domain.len() != 2 || !domain.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                SixGhz::Available {
                    domain: u8::from_str_radix(domain, 16).ok()?,
                    manual: reason
                        .trim()
                        .strip_prefix(", due to ")
                        .and_then(|reason| reason.split_ascii_whitespace().next())
                        == Some("REGU_RSN_MANUAL"),
                }
            } else {
                continue;
            };
            if state.replace(parsed).is_some() {
                return None;
            }
        }
        state
    }

    pub fn manual_us_supported(&self) -> bool {
        self.country == "US"
            && matches!(self.six_ghz(), Some(SixGhz::Available { domain, manual: true }) if domain != 0)
    }
}

pub fn status(t: &mut impl Transport) -> Result<Status> {
    read_status(t, Duration::from_millis(100))
}
fn read_status(t: &mut impl Transport, delay: Duration) -> Result<Status> {
    let country = country(t)?;
    let info = diagnostic(t, Command::Info, delay)?;
    let status = Status { country, info };
    if !status.info.contains("6G Info") || status.six_ghz().is_none() {
        return Err(format!("无法识别驱动返回的 6 GHz 状态。\n{}", status.info));
    }
    Ok(status)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingOutcome {
    Applied,
    Rejected,
    NotApplied,
    PartiallyApplied,
    Uncertain,
}

pub struct Setting {
    pub reply: Result<String>,
    pub after: Result<Status>,
    pub outcome: SettingOutcome,
}

pub fn set_us_if_needed(t: &mut impl Transport, before: &Status) -> Option<Setting> {
    set_and_check(t, before, Duration::from_millis(100))
}

fn set_and_check(t: &mut impl Transport, before: &Status, delay: Duration) -> Option<Setting> {
    if before.manual_us_supported() {
        return None;
    }
    let reply = diagnostic(t, Command::ManualUs, delay);
    let rejected = reply
        .as_ref()
        .is_ok_and(|s| s.contains("Invalid country code!"));
    let accepted = reply
        .as_ref()
        .is_ok_and(|s| s.contains("Country code has changed to US"));
    if accepted == rejected {
        // Do not overwrite a possibly still-running diagnostic with another submit.
        let observed = country(t);
        return Some(Setting {
            reply,
            after: Err(format!(
                "结果不确定；只复查国家码：{observed:?}。未覆盖诊断缓冲，未重发。"
            )),
            outcome: SettingOutcome::Uncertain,
        });
    }

    let after = read_status(t, delay);
    let outcome = match &after {
        Ok(state) if accepted && state.manual_us_supported() => SettingOutcome::Applied,
        Ok(state) => {
            let before_six = before.six_ghz();
            let after_six = state.six_ghz();
            let country_comparable = before.country_known() && state.country_known();
            let six_comparable = before_six.is_some() && after_six.is_some();
            let unchanged = country_comparable
                && state.country == before.country
                && six_comparable
                && after_six == before_six;
            if unchanged {
                if accepted {
                    SettingOutcome::NotApplied
                } else {
                    SettingOutcome::Rejected
                }
            } else if accepted
                && ((country_comparable && state.country != before.country)
                    || (six_comparable && after_six != before_six))
            {
                SettingOutcome::PartiallyApplied
            } else {
                SettingOutcome::Uncertain
            }
        }
        _ => SettingOutcome::Uncertain,
    };
    Some(Setting {
        reply,
        after,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn block(text: &str, sequence: u32) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [0, 0, sequence, text.len() as u32] {
            put(&mut b, v);
        }
        b.extend(text.as_bytes());
        b
    }
    #[test]
    fn invalid_country_reports_bytes_without_relaxing_validation() {
        struct CountryReply(Vec<u8>);
        impl Transport for CountryReply {
            fn exchange(&mut self, command: Command) -> Result<Vec<u8>> {
                assert_eq!(command, Command::Country);
                Ok(self.0.clone())
            }
        }
        for (bytes, hex) in [
            (vec![], "[]"),
            (vec![0, b'S'], "[00, 53]"),
            (b"US\0".to_vec(), "[55, 53, 00]"),
            (vec![0xFF, 0x80], "[FF, 80]"),
            (b"?!".to_vec(), "[3F, 21]"),
        ] {
            let len = bytes.len();
            let error = country(&mut CountryReply(bytes)).unwrap_err();
            assert!(error.contains(&format!("payload_len={len}")));
            assert!(error.contains(&format!("payload_hex={hex}")));
        }
        assert_eq!(country(&mut CountryReply(b"US".to_vec())).unwrap(), "US");
        assert_eq!(country(&mut CountryReply(b"00".to_vec())).unwrap(), "00");
        assert_eq!(
            country(&mut CountryReply(vec![0, 0])).unwrap(),
            UNKNOWN_COUNTRY
        );
    }
    #[test]
    fn unknown_country_still_reads_info_and_never_means_success() {
        let mut t = Mock {
            country: [0, 0],
            ..Mock::new()
        };
        let status = read_status(&mut t, Duration::ZERO).unwrap();
        assert_eq!(status.country, UNKNOWN_COUNTRY);
        assert!(status.info.contains("6G Info"));
        assert!(!status.country_known());
        assert!(!status.manual_us_supported());
        assert!(t.commands.contains(&Command::Info));
        assert_eq!(t.writes(), 0);
        let result = set_and_check(&mut t, &status, Duration::ZERO).unwrap();
        assert_eq!(t.writes(), 1);
        assert_eq!(result.outcome, SettingOutcome::Uncertain);
        assert!(!result.after.unwrap().manual_us_supported());
    }
    #[test]
    fn layouts_and_bounds() {
        let p = packet(Command::ManualUs);
        assert_eq!(p.len(), 376);
        assert_eq!(word(&p, 24).unwrap(), 0xff818040);
        assert_eq!(
            &p[40..56],
            &[0, 0, 0, 0, 0, 0, 0, 0, 29, 0, 0, 0, 3, 0, 0, 0]
        );
        assert_eq!(&p[56..72], b"67\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&p[72..88], b"US\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        assert!(p[88..].iter().all(|b| *b == 0));
        let p = packet(Command::Country);
        let mut r = p.clone();
        r[28..32].copy_from_slice(&2u32.to_le_bytes());
        r[32..36].fill(0);
        r[40..42].copy_from_slice(b"US");
        assert_eq!(decode(&p, &r, r.len()).unwrap(), b"US");
        assert!(decode(&p, &p, p.len()).is_err());
        assert!(decode(&p, &r, 41).is_err());
        r[0] ^= 1;
        assert!(decode(&p, &r, r.len()).is_err());
        for len in 0..16 {
            assert!(Output::default().push(&vec![0; len]).is_err());
        }
        let mut output = Output::default();
        assert!(output.push(&block("abc\0padding", 1)).unwrap());
        assert_eq!(output.bytes, b"abc");
        assert!(output.push(&block("changed", 2)).is_err());
    }
    struct Mock {
        commands: Vec<Command>,
        fail: bool,
        fail_recheck: bool,
        fail_country_once: bool,
        done: bool,
        completions: usize,
        country: [u8; 2],
        info: &'static str,
        reply: &'static str,
        current: Command,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                commands: Vec::new(),
                fail: false,
                fail_recheck: false,
                fail_country_once: false,
                done: false,
                completions: 0,
                country: *b"US",
                info: "6G Info\n6G Support (domain:05), due to REGU_RSN_MANUAL",
                reply: "Country code has changed to US",
                current: Command::Info,
            }
        }

        fn writes(&self) -> usize {
            self.commands
                .iter()
                .filter(|&&command| command == Command::ManualUs)
                .count()
        }
    }

    impl Transport for Mock {
        fn exchange(&mut self, c: Command) -> Result<Vec<u8>> {
            self.commands.push(c);
            match c {
                Command::Country => {
                    if std::mem::take(&mut self.fail_country_once) {
                        assert_eq!(self.completions, 1, "record write completion before country readback");
                        Err("temporary country read error".into())
                    } else {
                        Ok(self.country.to_vec())
                    }
                }
                Command::Done => Ok(u32::from(std::mem::take(&mut self.done)).to_le_bytes().to_vec()),
                Command::ManualUs if self.fail => Err("transport failed".into()),
                Command::Info if self.fail_recheck => Err("readback failed".into()),
                Command::ManualUs | Command::Info => {
                    self.current = c;
                    self.done = true;
                    Ok(vec![])
                }
                Command::Output => Ok(block(
                    if self.current == Command::Info {
                        self.info
                    } else {
                        self.reply
                    },
                    1,
                )),
            }
        }

        fn diagnostic_completed(&mut self) -> Result<()> {
            self.completions += 1;
            Ok(())
        }
    }

    #[test]
    fn completion_is_recorded_before_a_failed_country_read() {
        let before = Status {
            country: "CN".into(),
            info: "6G Info\n6G NOT Support".into(),
        };
        let mut transport = Mock { fail_country_once: true, ..Mock::new() };
        let setting = set_and_check(&mut transport, &before, Duration::ZERO).unwrap();
        assert_eq!(setting.outcome, SettingOutcome::Uncertain);
        assert_eq!(setting.after.unwrap_err(), "temporary country read error");
        assert!(!confirm_diagnostic_completion(&mut transport).unwrap());
        assert_eq!(transport.completions, 1);
        assert!(read_status(&mut transport, Duration::ZERO).unwrap().manual_us_supported());
        assert_eq!(transport.writes(), 1);
    }

    #[test]
    fn one_write_and_recheck_including_rejection() {
        let before = Status {
            country: "CN".into(),
            info: "6G Info\n6G NOT Support".into(),
        };
        for (mock, outcome, full_recheck) in [
            (Mock::new(), SettingOutcome::Applied, true),
            (
                Mock {
                    fail: true,
                    ..Mock::new()
                },
                SettingOutcome::Uncertain,
                false,
            ),
            (
                Mock {
                    reply: "Acknowledged",
                    ..Mock::new()
                },
                SettingOutcome::Uncertain,
                false,
            ),
            (
                Mock {
                    fail_recheck: true,
                    ..Mock::new()
                },
                SettingOutcome::Uncertain,
                true,
            ),
            (
                Mock {
                    country: *b"CN",
                    info: "6G Info\n6G NOT Support",
                    ..Mock::new()
                },
                SettingOutcome::NotApplied,
                true,
            ),
            (
                Mock {
                    info: "6G Info\n6G NOT Support",
                    ..Mock::new()
                },
                SettingOutcome::PartiallyApplied,
                true,
            ),
            (
                Mock {
                    country: *b"CN",
                    ..Mock::new()
                },
                SettingOutcome::PartiallyApplied,
                true,
            ),
            (
                Mock {
                    country: *b"CN",
                    info: "6G Info\n6G NOT Support",
                    reply: "Invalid country code!",
                    ..Mock::new()
                },
                SettingOutcome::Rejected,
                true,
            ),
            (
                Mock {
                    reply: "Invalid country code!",
                    ..Mock::new()
                },
                SettingOutcome::Uncertain,
                true,
            ),
        ] {
            let mut t = mock;
            let result = set_and_check(&mut t, &before, Duration::ZERO).unwrap();
            assert_eq!(t.writes(), 1);
            assert_eq!(t.commands.contains(&Command::Info), full_recheck);
            assert_eq!(result.outcome, outcome);
        }
    }

    #[test]
    fn already_applied_or_unusable_status_requires_no_write() {
        let mut t = Mock::new();
        let before = read_status(&mut t, Duration::ZERO).unwrap();
        assert!(set_and_check(&mut t, &before, Duration::ZERO).is_none());
        assert_eq!(t.writes(), 0);

        for info in [
            "6G Info",
            "6G Info\n6G Support (domain:??), due to REGU_RSN_MANUAL",
            "6G Info\n6G NOT Support\n6G Support (domain:05), due to REGU_RSN_MANUAL",
        ] {
            let mut t = Mock {
                info,
                ..Mock::new()
            };
            assert!(read_status(&mut t, Duration::ZERO).is_err());
            assert_eq!(t.writes(), 0);
        }
    }

    #[test]
    fn no_false_success() {
        for info in [
            "6G NOT Support",
            "6G Support (domain:00), due to REGU_RSN_MANUAL",
            "6G Support (domain:05), due to REGU_RSN_11D",
            "6G Support (domain:05), due to REGU_RSN_MANUAL_OTHER",
        ] {
            assert!(
                !Status {
                    country: "US".into(),
                    info: info.into()
                }
                .manual_us_supported()
            );
        }
    }
}
