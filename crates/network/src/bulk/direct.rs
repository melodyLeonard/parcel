use std::{
    ffi::{CString, c_char, c_int, c_void},
    os::{fd::FromRawFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
};

use super::{Attempt, Connection, Socket, route};

unsafe extern "C" {
    fn parcel_direct(
        service: *const c_char,
        incoming: bool,
        count: u16,
        descriptors: *mut c_int,
        timeout_ms: u32,
        lan_ip: *const c_char,
        trial: bool,
        warm: bool,
        is_cancelled: unsafe extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
    ) -> c_int;
}

unsafe extern "C" fn is_cancelled(context: *const c_void) -> bool {
    // The synchronous bridge only polls this while the caller holds the flag.
    unsafe { &*context.cast::<AtomicBool>() }.load(Ordering::Acquire)
}

pub(super) fn connect(
    conn: Connection,
    incoming: bool,
    count: usize,
    attempt: Attempt,
    cancelled: &AtomicBool,
) -> Option<Vec<Socket>> {
    let trial = matches!(attempt, Attempt::Trial(_));
    let ip = match route(&conn) {
        Some((local, peer)) if local.ip().is_loopback() || local.ip() == peer.ip() => return None,
        Some((local, _)) => local.ip().to_string(),
        None if !trial => String::new(),
        None => return None,
    };
    let ip = CString::new(ip).ok()?;
    let mut bytes = [0; 16];
    let timeout = match attempt {
        Attempt::Regular => {
            conn.export_keying_material(&mut bytes, b"EXPORTER-parcel-bonjour-v1", &[])
                .ok()?;
            4500
        }
        Attempt::Trial(sequence) => {
            let mut context = [0; 5];
            context[..4].copy_from_slice(&sequence.to_be_bytes());
            context[4] = count as u8;
            conn.export_keying_material(&mut bytes, b"EXPORTER-parcel-apple-trial-v1", &context)
                .ok()?;
            10000
        }
        Attempt::Warm(stream) => {
            conn.export_keying_material(
                &mut bytes,
                b"EXPORTER-parcel-warm-apple-v1",
                &stream.to_be_bytes(),
            )
            .ok()?;
            9500
        }
    };
    let service = CString::new(format!("{:032x}", u128::from_be_bytes(bytes))).ok()?;
    let mut fds = vec![-1; count];
    // On success the bridge transfers ownership of exactly count nonblocking sockets.
    let ok = unsafe {
        parcel_direct(
            service.as_ptr(),
            incoming,
            count as u16,
            fds.as_mut_ptr(),
            timeout,
            ip.as_ptr(),
            trial,
            matches!(attempt, Attempt::Warm(_)),
            is_cancelled,
            std::ptr::from_ref(cancelled).cast(),
        )
    };
    if ok != 1 {
        return None;
    }
    let sockets: Vec<_> = fds
        .into_iter()
        .map(|fd| unsafe { UnixStream::from_raw_fd(fd) })
        .collect();
    sockets
        .into_iter()
        .map(|socket| {
            let socket = tokio::net::UnixStream::from_std(socket).ok()?;
            Some(Box::new(socket) as Socket)
        })
        .collect()
}
