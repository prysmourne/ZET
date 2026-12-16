//! Forward queued media without waiting for another datagram. The relay has
//! already authenticated both endpoints and the first packet's exact source.
use super::packet_error;
use std::{io, net::SocketAddr};
use tokio::{io::Interest, net::UdpSocket};

pub(super) const MAX_DATAGRAM: usize = u16::MAX as usize;
pub(crate) const LIMIT: usize = 8;

pub(crate) fn enabled() -> bool {
    #[cfg(feature = "qa")]
    if std::env::var_os("ZET_QA_NO_UDP_BATCH").is_some() {
        return false;
    }
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

// Only an unmarked RTP packet suggests another fragment is likely queued.
// Leave standalone checks, DTLS and the return path on the single-send path.
pub(super) fn more(packet: &[u8]) -> bool {
    packet.len() >= 12 && packet[0] >> 6 == 2 && packet[1] & 0x80 == 0
}

pub(super) async fn forward(
    local: &UdpSocket,
    source: SocketAddr,
    public: &UdpSocket,
    dest: SocketAddr,
    buf: &mut [u8],
    first: usize,
    enabled: &mut bool,
) -> io::Result<usize> {
    let mut sizes = [0; LIMIT];
    sizes[0] = first;
    let mut count = 1;
    let mut end = first;
    // Reserve room for a full datagram even when the previous packets were
    // larger than the normal media MTU. Never silently truncate a packet.
    while count < LIMIT && buf.len() - end >= MAX_DATAGRAM {
        let next = &mut buf[end..end + MAX_DATAGRAM];
        let len = match local.try_recv_from(next) {
            Ok((n, from)) if from == source => n,
            Ok(_) => break, // Same rule as Path::accepts after pinning.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || packet_error(&e) => break,
            Err(e) => return Err(e),
        };
        sizes[count] = len;
        count += 1;
        end += len;
        if !more(&next[..len]) {
            break;
        }
    }
    let sent = prefix(public, dest, &buf[..end], &sizes[..count], enabled).await;
    // A partial send acknowledges a prefix. Never repeat an accepted packet.
    let mut offset = sizes[..sent].iter().sum::<usize>();
    for &len in &sizes[sent..count] {
        if let Err(e) = public.send_to(&buf[offset..offset + len], dest).await
            && !packet_error(&e)
        {
            return Err(e);
        }
        offset += len;
    }
    Ok(count)
}

// Both the relay and Z1 supply complete, contiguous datagrams. The caller
// sends only the unaccepted suffix individually on partial or unsupported I/O.
pub(crate) async fn prefix(
    socket: &UdpSocket,
    dest: SocketAddr,
    data: &[u8],
    sizes: &[usize],
    enabled: &mut bool,
) -> usize {
    if !*enabled || sizes.len() < 2 {
        return 0;
    }
    debug_assert!(sizes.len() <= LIMIT);
    match socket
        .async_io(Interest::WRITABLE, || send(socket, dest, data, sizes))
        .await
    {
        Ok(n) => n,
        Err(e) if packet_error(&e) => 0,
        Err(_) => {
            *enabled = false;
            0
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn send(socket: &UdpSocket, dest: SocketAddr, data: &[u8], sizes: &[usize]) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    #[cfg(target_os = "linux")]
    type Message = libc::mmsghdr;
    // XNU sys/socket_private.h defines msghdr_x as the fields of msghdr
    // followed by a size_t. The unconnected send path takes a peer per entry.
    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct Message {
        msg_hdr: libc::msghdr,
        msg_datalen: usize,
    }
    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn sendmsg_x(fd: i32, messages: *const Message, count: u32, flags: i32) -> isize;
    }
    let address = socket2::SockAddr::from(dest);
    // SAFETY: These C structs consist only of integers and raw pointers.
    // Null control buffers, zero flags and zero output lengths are intentional.
    let mut messages: [Message; LIMIT] = unsafe { std::mem::zeroed() };
    let mut vectors = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }; LIMIT];
    let mut offset = 0;
    for (i, &len) in sizes.iter().enumerate() {
        let packet = &data[offset..offset + len];
        vectors[i].iov_base = packet.as_ptr().cast_mut().cast();
        vectors[i].iov_len = len;
        let header = &mut messages[i].msg_hdr;
        header.msg_name = address.as_ptr().cast_mut().cast();
        header.msg_namelen = address.len();
        header.msg_iov = &mut vectors[i];
        header.msg_iovlen = 1;
        offset += len;
    }
    // SAFETY: Only the initialized prefix is submitted. The socket, address,
    // message headers, vectors and payload stay live for the synchronous call.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::sendmmsg(
            socket.as_raw_fd(),
            messages.as_mut_ptr(),
            sizes.len() as u32,
            0,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { sendmsg_x(socket.as_raw_fd(), messages.as_ptr(), sizes.len() as u32, 0) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

#[cfg(windows)]
fn send(socket: &UdpSocket, dest: SocketAddr, data: &[u8], sizes: &[usize]) -> io::Result<usize> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        CMSGHDR, IPPROTO_UDP, UDP_SEND_MSG_SIZE, WSABUF, WSAGetLastError, WSAMSG, WSASendMsg,
    };

    // UDP segmentation accepts equal sizes and one optional shorter tail.
    // A different-sized datagram after that is sent separately.
    let segment = sizes[0];
    let mut count = sizes.iter().take_while(|&&n| n == segment).count();
    if sizes.get(count).is_some_and(|&n| n > 0 && n < segment) {
        count += 1;
    }
    let len = sizes[..count].iter().sum::<usize>();
    if count < 2 || len > MAX_DATAGRAM {
        return Ok(0);
    }
    let data = &data[..len];
    let address = socket2::SockAddr::from(dest);
    // WSACMSGHDR and data use pointer alignment. Include the trailing
    // WSA_CMSG_SPACE padding only in WSABUF.len, not in cmsg_len.
    #[repr(C)]
    struct SegmentSize {
        header: CMSGHDR,
        size: u32,
        #[cfg(target_pointer_width = "64")]
        padding: u32,
    }
    let mut control = SegmentSize {
        header: CMSGHDR {
            cmsg_len: size_of::<CMSGHDR>() + size_of::<u32>(),
            cmsg_level: IPPROTO_UDP,
            cmsg_type: UDP_SEND_MSG_SIZE,
        },
        size: segment as u32,
        #[cfg(target_pointer_width = "64")]
        padding: 0,
    };
    let mut buffer = WSABUF {
        len: len as u32,
        buf: data.as_ptr().cast_mut(),
    };
    let message = WSAMSG {
        name: address.as_ptr().cast_mut().cast(),
        namelen: address.len(),
        dwBufferCount: 1,
        lpBuffers: &mut buffer,
        Control: WSABUF {
            len: size_of::<SegmentSize>() as u32,
            buf: std::ptr::from_mut(&mut control).cast(),
        },
        dwFlags: 0,
    };
    let mut bytes = 0;
    // SAFETY: All buffers are live and correctly aligned. Non-overlapped
    // WSASendMsg consumes the entire UDP message synchronously or fails.
    let status = unsafe {
        WSASendMsg(
            socket.as_raw_socket() as usize,
            &message,
            0,
            &mut bytes,
            std::ptr::null_mut(),
            None,
        )
    };
    if status == 0 {
        Ok(count)
    } else {
        // SAFETY: Read the last error immediately on the calling thread.
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn send(_: &UdpSocket, _: SocketAddr, _: &[u8], _: &[usize]) -> io::Result<usize> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_media::bind_udp;
    use std::{
        net::Ipv4Addr,
        time::{Duration, Instant},
    };
    use tokio::time::timeout;

    fn socket() -> UdpSocket {
        bind_udp((Ipv4Addr::LOCALHOST, 0).into()).unwrap()
    }

    #[tokio::test]
    async fn relay_preserves_datagrams_and_checks_every_source() {
        let (source, local, public, viewer) = (socket(), socket(), socket(), socket());
        let addr = local.local_addr().unwrap();
        let mut buf = vec![0; 2 * MAX_DATAGRAM];
        let mut enabled = true;
        let mut expected = Vec::new();
        let rogue = socket();
        for (i, len) in [1208, 1208, 311, 554, 90, 8000, 1210, 55]
            .into_iter()
            .enumerate()
        {
            if i == 3 {
                rogue.send_to(b"wrong path", addr).await.unwrap();
            }
            let mut packet = vec![i as u8; len];
            packet[0] = 0x80;
            source.send_to(&packet, addr).await.unwrap();
            expected.push(packet);
        }
        source.send_to(b"last", addr).await.unwrap();
        let from = source.local_addr().unwrap();
        let mut sent = 0;
        while sent < expected.len() + 1 {
            let (n, sender) = timeout(Duration::from_secs(2), local.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            if sender != from {
                continue;
            }
            sent += forward(
                &local,
                from,
                &public,
                viewer.local_addr().unwrap(),
                &mut buf,
                n,
                &mut enabled,
            )
            .await
            .unwrap();
        }
        expected.push(b"last".to_vec());
        for packet in expected {
            let (n, _) = timeout(Duration::from_secs(2), viewer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buf[..n], packet);
        }
    }

    #[tokio::test]
    #[ignore = "release microbenchmark, run with --ignored --nocapture"]
    async fn compare_queued_udp() {
        let (source, local, public, viewer) = (socket(), socket(), socket(), socket());
        let addr = local.local_addr().unwrap();
        let dest = viewer.local_addr().unwrap();
        let mut buf = vec![0; 2 * MAX_DATAGRAM];
        let mut enabled = true;
        let mut samples = [Vec::new(), Vec::new()];
        let mut packet = [0; 1210];
        packet[0] = 0x80;
        for round in 0..2200 {
            let mode = round % 2;
            for i in 0..LIMIT {
                packet[2] = i as u8;
                source.send_to(&packet, addr).await.unwrap();
            }
            let mut sent = 0;
            let start = Instant::now();
            while sent < LIMIT {
                let (n, from) = local.recv_from(&mut buf[..MAX_DATAGRAM]).await.unwrap();
                if mode == 0 {
                    public.send_to(&buf[..n], dest).await.unwrap();
                    sent += 1;
                } else {
                    sent += forward(&local, from, &public, dest, &mut buf, n, &mut enabled)
                        .await
                        .unwrap();
                }
            }
            let elapsed = start.elapsed().as_nanos();
            assert!(enabled);
            for i in 0..LIMIT {
                let (n, _) = viewer.recv_from(&mut buf).await.unwrap();
                packet[2] = i as u8;
                assert_eq!(&buf[..n], &packet);
            }
            if round >= 200 {
                samples[mode].push(elapsed);
            }
        }
        for (label, mut times) in ["single", "batch"].into_iter().zip(samples) {
            times.sort_unstable();
            println!(
                "{label} ns per 8 x 1210 bytes, p50 {} p95 {} p99 {}",
                times[500], times[950], times[990]
            );
        }
    }
}
