use fesen_acl::{Rules, VIRTUAL};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    net::{Ipv4Addr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};
use url::Url;

pub const PROTOCOL: u8 = 1;
pub const LEASE: Duration = Duration::from_secs(60);
pub const HEARTBEAT: Duration = Duration::from_secs(8);
pub const PRESENCE_TIMEOUT: Duration = Duration::from_secs(48);
pub const MOBILE_HEARTBEAT_SECS: u16 = 45;
pub const MAX_HEARTBEAT_SECS: u16 = 60;
pub const ALPN: &[u8] = b"fesen/1";
pub const CERT_NAME: &str = "peer.fesen";
pub const PROBE_PREFIX: &[u8] = b"fesen-probe/1:";
pub const MAX_FRAME: usize = 1024 * 1024;
pub const MAX_REQUEST: usize = 64 * 1024;
pub const MAX_PUBLICATIONS: usize = 256;
pub const MAX_DEVICES: usize = 128;
pub const MAX_CANDIDATES: usize = 8;
pub const MAX_IPV6_CANDIDATES: usize = 4;
pub const MAX_SCOPE_MEMBERS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    Offline,
    DirectFailed,
    Conflict,
    Unauthorized,
    ScopeUnsupported,
    DeviceRevoked,
    TargetTimeout,
    TargetUnavailable,
    HttpInvalid,
    ProtocolMismatch,
    Invalid,
    Limit,
    NetworkChanged,
    NotConnected,
    Busy,
    Internal,
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Offline => "设备离线",
            Self::DirectFailed => "无法直连",
            Self::Conflict => "地址冲突",
            Self::Unauthorized => "未授权",
            Self::ScopeUnsupported => "受限共享已暂停，请将服务器升级至 0.1.31 或更高版本",
            Self::DeviceRevoked => "此设备已被撤销，请重新登录",
            Self::TargetTimeout => "目标超时",
            Self::TargetUnavailable => "目标不可达",
            Self::HttpInvalid => "HTTP 响应无效或不完整",
            Self::ProtocolMismatch => "目标协议不匹配",
            Self::Invalid => "输入无效",
            Self::Limit => "已达到组容量上限",
            Self::NetworkChanged => "网络已变更，共享已暂停",
            Self::NotConnected => "未连接服务器",
            Self::Busy => "设备忙",
            Self::Internal => "操作失败",
        })
    }
}
impl std::error::Error for Code {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    Tcp,
    Http,
    Https,
    Ssh,
    Rdp,
    Smb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceOs {
    Macos,
    Windows,
    Android,
    Linux,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ShareScope {
    #[default]
    Group,
    #[serde(rename = "self")]
    SelfOnly,
    Members {
        members: Vec<String>,
    },
}

impl ShareScope {
    pub fn is_group(&self) -> bool {
        matches!(self, Self::Group)
    }

    pub fn is_self(&self) -> bool {
        matches!(self, Self::SelfOnly)
    }

    pub fn checked(self) -> Result<Self, Code> {
        match self {
            Self::Group | Self::SelfOnly => Ok(self),
            Self::Members { mut members } => {
                if !members.iter().all(|m| valid_username(m)) {
                    return Err(Code::Invalid);
                }
                members.sort_unstable();
                members.dedup();
                if members.is_empty() {
                    return Err(Code::Invalid);
                }
                if members.len() > MAX_SCOPE_MEMBERS {
                    return Err(Code::Limit);
                }
                Ok(Self::Members { members })
            }
        }
    }

    pub fn checked_for_owner(self, owner_member: &str) -> Result<Self, Code> {
        match self {
            Self::Group | Self::SelfOnly => Ok(self),
            Self::Members { mut members } => {
                members.retain(|m| m != owner_member);
                Self::Members { members }.checked()
            }
        }
    }

    pub fn allows(&self, owner_member: &str, viewer_member: &str) -> bool {
        match self {
            Self::Group => true,
            Self::SelfOnly => viewer_member == owner_member,
            Self::Members { members } => {
                viewer_member == owner_member || members.iter().any(|m| m == viewer_member)
            }
        }
    }

    pub fn redacted_for(&self, owner_member: &str, viewer_member: &str) -> Self {
        if viewer_member == owner_member {
            return self.clone();
        }
        match self {
            Self::Group => Self::Group,
            Self::SelfOnly => Self::SelfOnly,
            Self::Members { .. } => Self::Members {
                members: vec![viewer_member.to_owned()],
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub id: String,
    pub name: String,
    pub rules: Rules,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow_local: bool,
    #[serde(default)]
    pub http: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ServiceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_os: Option<HostOs>,
    #[serde(default, skip_serializing_if = "ShareScope::is_group")]
    pub scope: ShareScope,
}

impl Publication {
    pub fn single_target(&self) -> Option<(Ipv4Addr, u16)> {
        let [port] = self.rules.ports.as_slice() else { return None };
        if port.start != port.end {
            return None;
        }
        Some((self.single_ip()?, port.start))
    }

    pub fn single_ip(&self) -> Option<std::net::Ipv4Addr> {
        match self.rules.ips.as_slice() {
            [r] if r.start == r.end => Some(r.start),
            _ => None,
        }
    }

    pub fn effective_kind(&self) -> ServiceKind {
        match self.kind {
            Some(kind) => kind,
            None if self.http => ServiceKind::Http,
            None => ServiceKind::Tcp,
        }
    }

    pub fn checked(mut self) -> Result<Self, Code> {
        if !valid_id(&self.id) || !valid_label(&self.name) {
            return Err(Code::Invalid);
        }
        self.rules = self.rules.checked().map_err(|_| Code::Invalid)?;
        self.scope = self.scope.checked()?;
        if self.follow_local && self.single_target().is_none() {
            return Err(Code::Invalid);
        }
        if let Some(kind) = self.kind {
            self.http = kind == ServiceKind::Http;
        }
        if self.single_ip().is_none() {
            self.host_os = None;
        }
        Ok(self)
    }
}

pub fn valid_label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 96 && !s.chars().any(char::is_control)
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn valid_machine_id(s: &str) -> bool {
    valid_id(s)
}

pub fn alias_name(label: &str) -> Result<String, Code> {
    let bare = label.trim().trim_end_matches('.').to_ascii_lowercase();
    let bare = bare.strip_suffix(".fesen").unwrap_or(&bare);
    if !(1..=63).contains(&bare.len())
        || bare.starts_with('-')
        || bare.ends_with('-')
        || !bare.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(Code::Invalid);
    }
    Ok(format!("{bare}.fesen"))
}

pub fn valid_username(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

pub fn valid_password(s: &str) -> bool {
    (8..=256).contains(&s.len())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offering {
    pub owner: String,
    pub member: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_os: Option<DeviceOs>,
    #[serde(flatten)]
    pub service: Publication,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceBinding {
    pub owner: String,
    pub port: u16,
}

impl Offering {
    pub fn binding(&self) -> Option<ServiceBinding> {
        let (_, port) = self.service.single_target()?;
        Some(ServiceBinding { owner: self.owner.clone(), port })
    }

    pub fn bound_ip(&self, binding: &ServiceBinding) -> Option<Ipv4Addr> {
        let (ip, port) = self.service.single_target()?;
        (self.owner == binding.owner && port == binding.port).then_some(ip)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberPref {
    pub service: String,
    #[serde(default)]
    pub remark: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<Ipv4Addr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ServiceBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalMapping {
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ServiceBinding>,
    pub target_ip: Ipv4Addr,
    pub target_port: u16,
    pub local_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalForwardStatus {
    pub service: String,
    pub target_ip: Ipv4Addr,
    pub target_port: u16,
    pub local_port: u16,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Code>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub machine_id: String,
    pub name: String,
    pub os: DeviceOs,
    #[serde(default)]
    pub shares: Vec<Publication>,
    #[serde(default)]
    pub forwards: Vec<LocalMapping>,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    pub certificate: Vec<u8>,
    /// Changes whenever the peer creates a new control session.
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub member: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberSummary {
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub online: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub peers: Vec<Peer>,
    pub services: Vec<Offering>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberSummary>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Credential {
    Password {
        username: String,
        password: String,
        label: String,
    },
    Resume {
        token: String,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Hello {
    pub version: u8,
    pub certificate: Vec<u8>,
    pub credential: Credential,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<DeviceOs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_secs: Option<u16>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Call {
    Publish {
        service: Publication,
    },
    Unpublish {
        id: String,
    },
    Candidates {
        local: Vec<SocketAddrV4>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra: Vec<SocketAddrV4>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ipv6: Vec<SocketAddrV6>,
    },
    Punch {
        peer: String,
    },
    Ping,
    Logout,
    RenameDevice {
        label: String,
    },
    SavePref {
        pref: MemberPref,
    },
    SaveProfile {
        profile: DeviceProfile,
    },
    DeleteProfile {
        machine_id: String,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub seq: u64,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Welcome {
        device: String,
        member: String,
        token: Option<String>,
        probe: String,
        udp_port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stun: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_admin: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heartbeat_secs: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_secs: Option<u16>,
    },
    Result {
        seq: u64,
        error: Option<Code>,
    },
    View {
        view: View,
    },
    Punch {
        peer: String,
        /// Session that produced these candidates. Absent on older servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
        candidates: Vec<SocketAddrV4>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ipv6: Vec<SocketAddrV6>,
    },
    Rejected {
        error: Code,
    },
    Revoked,
    Sync {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prefs: Vec<MemberPref>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        profiles: Vec<DeviceProfile>,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Open {
    pub service: String,
    pub target: SocketAddrV4,
}

pub fn candidate(addr: SocketAddrV4) -> bool {
    let ip = *addr.ip();
    (1..224).contains(&ip.octets()[0])
        && !ip.is_loopback()
        && !VIRTUAL.contains(ip)
        && addr.port() != 0
}

pub fn candidate6(addr: SocketAddrV6) -> bool {
    addr.port() != 0 && addr.scope_id() == 0 && addr.ip().octets()[0] & 0xe0 == 0x20
}

pub fn stun_endpoint(value: &str) -> Option<(&str, u16)> {
    let (host, port) = value.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    let name = host.strip_suffix('.').unwrap_or(host);
    if port == 0 || name.is_empty() || name.len() > 253 {
        return None;
    }
    name.split('.')
        .all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .then_some((host, port))
}

pub fn origin(address: &str) -> Result<Url, Code> {
    let address = address.trim();
    let url = if address.starts_with("fesen://") {
        let link = Url::parse(address).map_err(|_| Code::Invalid)?;
        let fields: Vec<_> = link.query_pairs().collect();
        if link.host_str() != Some("join")
            || !matches!(link.path(), "" | "/")
            || !link.username().is_empty()
            || link.password().is_some()
            || link.port().is_some()
            || link.fragment().is_some()
            || fields.len() != 1
            || fields[0].0 != "server"
        {
            return Err(Code::Invalid);
        }
        Url::parse(&fields[0].1).map_err(|_| Code::Invalid)?
    } else {
        Url::parse(address).map_err(|_| Code::Invalid)?
    };
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
    if !(url.scheme() == "https" || (loopback && url.scheme() == "http"))
        || url.host_str().is_none()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Code::Invalid);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ipv6_candidates_must_be_unscoped_global_unicast() {
        assert!(candidate6("[2001:db8::1]:4000".parse().unwrap()));
        for invalid in [
            "[::1]:4000",
            "[fe80::1]:4000",
            "[ff02::1]:4000",
            "[fc00::1]:4000",
            "[::ffff:192.0.2.1]:4000",
            "[2001:db8::1]:0",
        ] {
            assert!(!candidate6(invalid.parse().unwrap()));
        }
    }

    #[test]
    fn join_only_contains_origin() {
        assert_eq!(
            origin("fesen://join?server=https%3A%2F%2Fgroup.example")
                .unwrap()
                .as_str(),
            "https://group.example/"
        );
        assert!(origin("fesen://join?server=https://example.com&token=bad").is_err());
        assert!(origin("http://example.com").is_err());
        assert!(origin("https://guest@example.com").is_err());
        assert!(origin("http://127.0.0.1:8080").is_ok());
    }

    #[test]
    fn stun_requires_an_explicit_ipv4_or_dns_endpoint() {
        assert_eq!(
            stun_endpoint("stun.example:3478"),
            Some(("stun.example", 3478))
        );
        assert_eq!(stun_endpoint("127.0.0.1:3478"), Some(("127.0.0.1", 3478)));
        for bad in [
            "stun.example",
            "stun.example:0",
            "[::1]:3478",
            "https://stun.example:3478",
            "stun.example:3478/path",
            "user@stun.example:3478",
            "-stun.example:3478",
        ] {
            assert!(stun_endpoint(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn publication_normalizes_kind_http_and_single_host_os() {
        let single = Publication {
            follow_local: true,
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "host".into(),
            rules: Rules::parse("198.51.100.35", "22").unwrap(),
            http: true,
            kind: Some(ServiceKind::Ssh),
            host_os: Some(HostOs::Windows),
            scope: ShareScope::Group,
        }
        .checked()
        .unwrap();
        assert!(!single.http);
        assert_eq!(single.effective_kind(), ServiceKind::Ssh);
        assert_eq!(single.host_os, Some(HostOs::Windows));
        assert_eq!(single.scope, ShareScope::Group);
        let mut offering = Offering {
            owner: "publisher".into(),
            member: "alice".into(),
            device: None,
            device_os: None,
            service: single,
        };
        let binding = offering.binding().unwrap();
        offering.service.rules = Rules::parse("198.51.100.36", "22").unwrap();
        assert_eq!(offering.bound_ip(&binding), offering.service.single_ip());
        offering.owner = "other".into();
        assert_eq!(offering.bound_ip(&binding), None);
        offering.owner = "publisher".into();
        offering.service.rules = Rules::parse("198.51.100.36", "23").unwrap();
        assert_eq!(offering.bound_ip(&binding), None);
        offering.service.rules = Rules::parse("198.51.100.0/29", "22").unwrap();
        assert_eq!(offering.bound_ip(&binding), None);
        assert_eq!(offering.service.checked(), Err(Code::Invalid));

        let http_kind = Publication {
            follow_local: false,
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "web".into(),
            rules: Rules::parse("198.51.100.35", "80").unwrap(),
            http: false,
            kind: Some(ServiceKind::Http),
            host_os: None,
            scope: ShareScope::SelfOnly,
        }
        .checked()
        .unwrap();
        assert!(http_kind.http);
        assert_eq!(http_kind.effective_kind(), ServiceKind::Http);
        assert_eq!(http_kind.scope, ShareScope::SelfOnly);

        let range = Publication {
            follow_local: false,
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "range".into(),
            rules: Rules::parse("198.51.100.0/29", "80").unwrap(),
            http: true,
            kind: None,
            host_os: Some(HostOs::Linux),
            scope: ShareScope::Members {
                members: vec!["bob".into(), "alice".into(), "bob".into()],
            },
        }
        .checked()
        .unwrap();
        assert_eq!(range.host_os, None);
        assert_eq!(range.effective_kind(), ServiceKind::Http);
        assert_eq!(
            range.scope,
            ShareScope::Members {
                members: vec!["alice".into(), "bob".into()],
            }
        );

        let invalid_scope = Publication {
            follow_local: false,
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "bad-scope".into(),
            rules: Rules::parse("198.51.100.35", "80").unwrap(),
            http: false,
            kind: None,
            host_os: None,
            scope: ShareScope::Members { members: vec![] },
        };
        assert_eq!(invalid_scope.checked(), Err(Code::Invalid));
    }

    #[test]
    fn share_scope_validation_allows_and_redaction() {
        assert!(ShareScope::Group.is_group());
        assert!(!ShareScope::Group.is_self());
        assert!(ShareScope::SelfOnly.is_self());
        assert!(!ShareScope::SelfOnly.is_group());
        assert_eq!(ShareScope::default(), ShareScope::Group);

        assert_eq!(ShareScope::Group.checked(), Ok(ShareScope::Group));
        assert_eq!(ShareScope::SelfOnly.checked(), Ok(ShareScope::SelfOnly));
        assert_eq!(
            ShareScope::Group.checked_for_owner("alice"),
            Ok(ShareScope::Group)
        );
        assert_eq!(
            ShareScope::SelfOnly.checked_for_owner("alice"),
            Ok(ShareScope::SelfOnly)
        );

        assert_eq!(
            ShareScope::Members {
                members: vec!["carol".into(), "bob".into(), "carol".into()],
            }
            .checked(),
            Ok(ShareScope::Members {
                members: vec!["bob".into(), "carol".into()],
            })
        );
        assert_eq!(
            ShareScope::Members { members: vec![] }.checked(),
            Err(Code::Invalid)
        );
        assert_eq!(
            ShareScope::Members {
                members: vec!["bad user".into()],
            }
            .checked(),
            Err(Code::Invalid)
        );
        let at_limit: Vec<String> = (0..MAX_SCOPE_MEMBERS).map(|i| format!("u{i}")).collect();
        let mut with_dup = at_limit.clone();
        with_dup.push("u0".into());
        assert!(matches!(
            ShareScope::Members { members: with_dup }.checked(),
            Ok(ShareScope::Members { members }) if members.len() == MAX_SCOPE_MEMBERS
        ));
        let mut over_limit = at_limit;
        over_limit.push("overflow".into());
        assert_eq!(
            ShareScope::Members {
                members: over_limit,
            }
            .checked(),
            Err(Code::Limit)
        );

        assert_eq!(
            ShareScope::Members {
                members: vec!["alice".into()],
            }
            .checked_for_owner("alice"),
            Err(Code::Invalid)
        );
        assert_eq!(
            ShareScope::Members {
                members: vec!["carol".into(), "alice".into(), "bob".into()],
            }
            .checked_for_owner("alice"),
            Ok(ShareScope::Members {
                members: vec!["bob".into(), "carol".into()],
            })
        );

        assert!(ShareScope::Group.allows("alice", "bob"));
        assert!(ShareScope::SelfOnly.allows("alice", "alice"));
        assert!(!ShareScope::SelfOnly.allows("alice", "bob"));

        let shared = ShareScope::Members {
            members: vec!["bob".into(), "carol".into()],
        };
        assert!(shared.allows("alice", "alice"));
        assert!(shared.allows("alice", "bob"));
        assert!(!shared.allows("alice", "dave"));

        assert_eq!(
            ShareScope::Group.redacted_for("alice", "bob"),
            ShareScope::Group
        );
        assert_eq!(
            ShareScope::SelfOnly.redacted_for("alice", "bob"),
            ShareScope::SelfOnly
        );
        assert_eq!(shared.redacted_for("alice", "alice"), shared);
        assert_eq!(
            shared.redacted_for("alice", "bob"),
            ShareScope::Members {
                members: vec!["bob".into()],
            }
        );
    }
}
