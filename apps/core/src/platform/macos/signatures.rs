use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    net::Ipv4Addr,
    ptr::{null, null_mut},
};

type Ref = *const c_void;
const UTF8: u32 = 0x0800_0100;

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyMultiple(store: Ref, keys: Ref, patterns: Ref) -> Ref;
    static kSCPropInterfaceName: Ref;
    static kSCPropNetIPv4Router: Ref;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(allocator: Ref, string: *const c_char, encoding: u32) -> Ref;
    fn CFArrayCreate(allocator: Ref, values: *const Ref, count: isize, callbacks: Ref) -> Ref;
    fn CFGetTypeID(value: Ref) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFDictionaryGetCount(dict: Ref) -> isize;
    fn CFDictionaryGetKeysAndValues(dict: Ref, keys: *mut Ref, values: *mut Ref);
    fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Ref;
    fn CFStringGetCString(value: Ref, buffer: *mut c_char, capacity: isize, encoding: u32) -> u8;
    fn CFRelease(value: Ref);
}

struct Owned(Ref);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

pub(super) type Signatures = HashMap<(String, Ipv4Addr), Option<String>>;

pub(super) fn read() -> Signatures {
    let mut signatures = Signatures::new();
    // Create/Copy results are owned. The array borrows its pattern, and all
    // dictionary values are borrowed until the snapshot is released.
    unsafe {
        let pattern = Owned(CFStringCreateWithCString(
            null(),
            c"^State:/Network/Service/[^/]+/IPv4$".as_ptr(),
            UTF8,
        ));
        let key = Owned(CFStringCreateWithCString(
            null(),
            c"NetworkSignature".as_ptr(),
            UTF8,
        ));
        if pattern.0.is_null() || key.0.is_null() {
            return signatures;
        }
        let patterns = Owned(CFArrayCreate(null(), &pattern.0, 1, null()));
        if patterns.0.is_null() {
            return signatures;
        }
        let snapshot = Owned(SCDynamicStoreCopyMultiple(null(), null(), patterns.0));
        if snapshot.0.is_null() {
            return signatures;
        }
        let mut services = vec![null(); CFDictionaryGetCount(snapshot.0) as usize];
        CFDictionaryGetKeysAndValues(snapshot.0, null_mut(), services.as_mut_ptr());
        for service in services {
            if service.is_null() || CFGetTypeID(service) != CFDictionaryGetTypeID() {
                continue;
            }
            let field = |key| {
                let value = CFDictionaryGetValue(service, key);
                let mut bytes = [0; 1024];
                if value.is_null()
                    || CFGetTypeID(value) != CFStringGetTypeID()
                    || CFStringGetCString(value, bytes.as_mut_ptr(), bytes.len() as isize, UTF8)
                        == 0
                {
                    return None;
                }
                CStr::from_ptr(bytes.as_ptr())
                    .to_str()
                    .ok()
                    .map(str::to_owned)
            };
            if let (Some(name), Some(router), Some(signature)) = (
                field(kSCPropInterfaceName),
                field(kSCPropNetIPv4Router).and_then(|s| s.parse().ok()),
                field(key.0),
            ) {
                let mac = parse(router, &signature);
                signatures
                    .entry((name, router))
                    .and_modify(|old| {
                        if *old != mac {
                            *old = None;
                        }
                    })
                    .or_insert(mac);
            }
        }
    }
    signatures
}

pub(super) fn parse(router: Ipv4Addr, signature: &str) -> Option<String> {
    let mut gateway = None;
    let mut mac = None;
    for entry in signature.split(';') {
        let Some((key, value)) = entry.trim().split_once('=') else {
            continue;
        };
        let value = value
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(value);
        match key {
            "IPv4.Router" if gateway.is_none() => gateway = Some(value.parse::<Ipv4Addr>().ok()?),
            "IPv4.RouterHardwareAddress" if mac.is_none() => {
                let mut bytes = [0u8; 6];
                let mut parts = value.split(':');
                for byte in &mut bytes {
                    let part = parts.next()?;
                    if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return None;
                    }
                    *byte = u8::from_str_radix(part, 16).ok()?;
                }
                if parts.next().is_some() || bytes == [0; 6] || bytes[0] & 1 != 0 {
                    return None;
                }
                mac = Some(hex::encode(bytes));
            }
            "IPv4.Router" | "IPv4.RouterHardwareAddress" => return None,
            _ => {}
        }
    }
    if gateway == Some(router) { mac } else { None }
}
