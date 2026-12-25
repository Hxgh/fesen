use std::{
    ffi::{CStr, c_char},
    io,
    net::Ipv4Addr,
};

// Darwin dnsinfo.h uses 4-byte packing, including pointer arrays. Read the
// same snapshot as scutil --dns without invoking a subprocess from netd.
#[repr(C, packed(4))]
struct Resolver {
    domain: *const c_char,
    count: i32,
    servers: *const *const libc::sockaddr,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct List {
    count: i32,
    entries: *const *const Resolver,
}

#[repr(C, packed(4))]
struct Config {
    global: List,
    scoped: List,
    generation: u64,
    service: List,
}

unsafe extern "C" {
    fn dns_configuration_copy() -> *mut Config;
    fn dns_configuration_free(config: *mut Config);
}

fn include(domain: &[u8], ip: Ipv4Addr, own: Option<Ipv4Addr>) -> bool {
    let domain = domain.strip_suffix(b".").unwrap_or(domain);
    !domain.eq_ignore_ascii_case(b"fesen") && Some(ip) != own
}

pub(super) fn read(own: Option<Ipv4Addr>) -> io::Result<Vec<Ipv4Addr>> {
    let mut ips = Vec::new();
    // All pointers below are borrowed from the immutable config until free.
    unsafe {
        let config = dns_configuration_copy();
        if config.is_null() {
            return Err(io::Error::other("DNS snapshot unavailable"));
        }
        for list in [(*config).global, (*config).scoped, (*config).service] {
            if list.count <= 0 || list.entries.is_null() {
                continue;
            }
            for i in 0..list.count {
                let r = list.entries.add(i as usize).read_unaligned();
                if r.is_null() || (*r).count <= 0 || (*r).servers.is_null() {
                    continue;
                }
                let domain = if (*r).domain.is_null() {
                    &[][..]
                } else {
                    CStr::from_ptr((*r).domain).to_bytes()
                };
                for j in 0..(*r).count {
                    let sa = (*r).servers.add(j as usize).read_unaligned();
                    if sa.is_null() {
                        continue;
                    }
                    if i32::from((*sa).sa_family) == libc::AF_INET {
                        let addr = sa.cast::<libc::sockaddr_in>().read_unaligned();
                        let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
                        if include(domain, ip, own) {
                            ips.push(ip);
                        }
                    }
                }
            }
        }
        dns_configuration_free(config);
    }
    ips.sort_unstable();
    ips.dedup();
    Ok(ips)
}

#[test]
fn ignores_only_our_domain_and_resolver() {
    let ip = Ipv4Addr::new(192, 0, 2, 3);
    assert!(!include(b"FeSen.", ip, None));
    assert!(!include(b"", ip, Some(ip)));
    assert!(include(b"example.com", ip, None));
    assert!(include(b"", ip, None));
}
