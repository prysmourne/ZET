use super::*;
use crate::{
    address_book::{self, Computer, Edit},
    direct::{self, Identity},
};
use tokio::{io::AsyncReadExt, net::UdpSocket};
use uuid::Uuid;

fn loopback() -> SocketAddr {
    ([127, 0, 0, 1], 0).into()
}

fn offer() -> Invitation {
    Invitation::new(
        Uuid::new_v4(),
        "offer",
        "v=0\r\na=ice-ufrag:test\r\na=ice-pwd:0123456789012345678901\r\n".into(),
        Default::default(),
    )
}

async fn sockets() -> Sockets {
    Sockets::bind(loopback()).await.unwrap()
}

async fn both_held(sockets: &Sockets) {
    let addr = sockets.tcp.local_addr().unwrap();
    assert_eq!(addr, sockets.media.public_addr());
    assert!(TcpListener::bind(addr).await.is_err());
    assert!(UdpSocket::bind(addr).await.is_err());
}

#[tokio::test]
async fn stale_or_incompatible_answers_leave_the_host_ready_for_a_new_approval() {
    async fn approve(host: &DirectHost) -> Uuid {
        let request = Uuid::new_v4();
        let addr = host.local_addr();
        let key = host.pairing_code();
        assert!(
            direct::fetch_offer(addr, key, request)
                .await
                .unwrap()
                .is_none()
        );
        let card = host.requests().pop().unwrap();
        host.approve_request(card.ip, card.id).unwrap();
        assert!(
            direct::fetch_offer(addr, key, request)
                .await
                .unwrap()
                .is_some()
        );
        request
    }

    let make_answer = |id, video_port, control_port| {
        let fingerprint = ["01"; 32].join(":");
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=ice-ufrag:test\r\na=ice-pwd:0123456789012345678901\r\na=fingerprint:sha-256 {fingerprint}\r\nm=video {video_port} UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=42e034\r\nm=application {control_port} UDP/DTLS/SCTP webrtc-datachannel\r\na=sctp-port:5000\r\n"
        );
        Invitation::new(id, "answer", sdp, Default::default())
            .encoded()
            .unwrap()
    };
    let offer = offer();
    let current = make_answer(offer.id, 9, 9);
    let incompatible = [
        make_answer(Uuid::new_v4(), 9, 9),
        make_answer(offer.id, 0, 9),
        make_answer(offer.id, 9, 0),
    ];
    let mut binding = Binding::listen(loopback(), offer, None).await.unwrap();
    let addr = binding.signaling.local_addr();
    let key = binding.signaling.pairing_code().to_owned();

    for answer in incompatible {
        let request = approve(&binding.signaling).await;
        assert!(
            direct::send_answer(addr, &key, request, &answer)
                .await
                .is_err()
        );
        assert!(binding.answer().await.unwrap().is_none());
    }
    let fresh = approve(&binding.signaling).await;
    direct::send_answer(addr, &key, fresh, &current)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while binding.answer().await.unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    binding.close().await;
}

#[tokio::test]
async fn occupied_tcp_releases_the_candidate_udp_and_uses_the_second_port() {
    let Sockets { tcp, media } = sockets().await;
    let first = tcp.local_addr().unwrap();
    let other = sockets().await;
    let second = other.media.public_addr();
    drop(media);
    drop(other);

    let selected = Sockets::automatic(loopback(), [first.port(), second.port()])
        .await
        .unwrap();
    assert_eq!(selected.media.public_addr(), second);
    both_held(&selected).await;
    UdpSocket::bind(first).await.unwrap();
}

#[tokio::test]
async fn occupied_udp_keeps_tcp_free_and_uses_the_second_port() {
    let Sockets { tcp, media } = sockets().await;
    let first = media.public_addr();
    let other = sockets().await;
    let second = other.media.public_addr();
    drop(tcp);
    drop(other);

    let selected = Sockets::automatic(loopback(), [first.port(), second.port()])
        .await
        .unwrap();
    assert_eq!(selected.media.public_addr(), second);
    both_held(&selected).await;
    TcpListener::bind(first).await.unwrap();
}

#[tokio::test]
async fn occupied_preferred_ports_fall_back_to_one_os_assignment_and_fixed_binds_stay_fixed() {
    let primary = sockets().await;
    let secondary = sockets().await;
    let first = primary.media.public_addr();
    let second = secondary.media.public_addr();
    let selected = Sockets::automatic(loopback(), [first.port(), second.port()])
        .await
        .unwrap();
    let assigned = selected.media.public_addr();
    assert!(![first, second, loopback()].contains(&assigned));
    both_held(&selected).await;
    let error = Binding::for_host(first, offer(), None, false, false)
        .await
        .err()
        .unwrap();
    assert!(error.contains(&first.to_string()));
    drop(selected);
    let fixed = Binding::for_host(assigned, offer(), None, false, false)
        .await
        .unwrap();
    assert_eq!(fixed.addresses(), [assigned]);
    fixed.close().await;
    assert_eq!(
        Sockets::bind(assigned).await.unwrap().media.public_addr(),
        assigned
    );
}

#[tokio::test]
async fn simultaneous_hosts_retain_two_distinct_socket_pairs() {
    let first = sockets().await;
    let second = sockets().await;
    let ports = [
        first.media.public_addr().port(),
        second.media.public_addr().port(),
    ];
    drop((first, second));

    let (left, right) = tokio::join!(
        Sockets::automatic(loopback(), ports),
        Sockets::automatic(loopback(), ports)
    );
    let (left, right) = (left.unwrap(), right.unwrap());
    let actual = [
        left.media.public_addr().port(),
        right.media.public_addr().port(),
    ];
    assert!(actual == ports || actual == [ports[1], ports[0]]);
    tokio::join!(both_held(&left), both_held(&right));
}

#[tokio::test]
async fn a_changed_port_can_be_repaired_explicitly_without_retargeting_saved_keys() {
    let directory = tempfile::tempdir().unwrap();
    let identity = Identity {
        name: "Workstation".into(),
    };
    let create = || HostIdentity::load(directory.path(), identity.clone(), None).unwrap();
    let old = Binding::listen(loopback(), offer(), Some(create()))
        .await
        .unwrap();
    let next = Binding::listen(loopback(), offer(), Some(create()))
        .await
        .unwrap();
    let book = tempfile::tempdir().unwrap();

    async fn pair(host: &Binding) -> Computer {
        let address = address_book::endpoint(&host.signaling.local_addr().to_string()).unwrap();
        let identity = Identity {
            name: "My laptop".into(),
        };
        let request = Uuid::new_v4();
        let key = host.signaling.pairing_code();
        assert!(
            direct::pair(address, key, request, &identity)
                .await
                .unwrap()
                .is_none()
        );
        let card = host.signaling.requests().pop().unwrap();
        host.signaling.approve_request(card.ip, card.id).unwrap();
        let paired = direct::pair(address, key, request, &identity)
            .await
            .unwrap()
            .unwrap();
        Computer {
            address,
            name: paired.name,
            credential: Some(paired.credential),
        }
    }

    let first = pair(&old).await;
    address_book::update(book.path(), Edit::Save(first.clone())).unwrap();
    assert_eq!(
        address_book::update(book.path(), Edit::List).unwrap(),
        std::slice::from_ref(&first)
    );
    assert!(!next.signaling.tcp_seen());
    let replacement = pair(&next).await;
    assert!(first.credential != replacement.credential);
    let entries = address_book::update(book.path(), Edit::Save(replacement.clone())).unwrap();
    assert_eq!(entries, [first.clone(), replacement.clone()]);
    assert_eq!(
        address_book::update(book.path(), Edit::Remove(first.address)).unwrap(),
        [replacement]
    );
    tokio::join!(old.close(), next.close());
}

#[tokio::test]
async fn a_silent_first_port_sees_only_the_noise_hello_and_the_chosen_pair_can_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let name = Identity {
        name: "Private laptop name".into(),
    };
    let host = HostIdentity::load(dir.path(), name.clone(), None).unwrap();
    let correct = Binding::listen(loopback(), offer(), Some(host))
        .await
        .unwrap();
    let silent = TcpListener::bind(loopback()).await.unwrap();
    let wrong = silent.local_addr().unwrap();
    let observed = tokio::spawn(async move {
        let (mut stream, _) = silent.accept().await.unwrap();
        let mut received = Vec::new();
        stream.read_to_end(&mut received).await.unwrap();
        received
    });
    let key = correct.signaling.pairing_code();
    let actual = correct.signaling.local_addr();
    let joined = direct::Authenticated::for_pair(&[wrong, actual], key)
        .await
        .unwrap();
    assert_eq!(joined.address, actual);
    assert!(correct.signaling.requests().is_empty());
    let hello = observed.await.unwrap();
    // NNpsk0 sends an ephemeral public key and a tag over an empty payload.
    assert_eq!(hello.len(), 32 + 16);
    let id = Uuid::new_v4();
    assert!(joined.pair(id, &name).await.unwrap().is_none());
    assert_eq!(correct.signaling.requests().len(), 1);
    direct::cancel_pair(actual, key, id).await.unwrap();
    assert!(correct.signaling.requests().is_empty());
    correct.close().await;
}

#[tokio::test]
async fn a_saved_key_rejects_a_different_host_on_the_old_port_and_keeps_trust_on_the_new_port() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let name = Identity {
        name: "Same name".into(),
    };
    let setup = |folder: &std::path::Path| HostIdentity::load(folder, name.clone(), None).unwrap();
    let original = Binding::listen(loopback(), offer(), Some(setup(dir.path())))
        .await
        .unwrap();
    let old = original.signaling.local_addr();
    let approved = Uuid::new_v4();
    let key = original.signaling.pairing_code();
    direct::pair(old, key, approved, &name).await.unwrap();
    let card = original.signaling.requests().pop().unwrap();
    original
        .signaling
        .approve_trusting(card.ip, card.id)
        .await
        .unwrap();
    let saved = direct::pair(old, key, approved, &name)
        .await
        .unwrap()
        .unwrap()
        .credential;
    original.close().await;
    let unrelated = Binding::listen(old, offer(), Some(setup(other.path())))
        .await
        .unwrap();
    let owned = Binding::listen(loopback(), offer(), Some(setup(dir.path())))
        .await
        .unwrap();
    let current = owned.signaling.local_addr();
    let joined = direct::Authenticated::for_view(&[old, current], &saved)
        .await
        .unwrap();
    assert!(unrelated.signaling.tcp_seen() && unrelated.signaling.requests().is_empty());
    assert_eq!(joined.address, current);
    assert!(joined.view(Uuid::new_v4(), &name).await.unwrap().is_some());
    assert!(owned.signaling.requests().is_empty());
    tokio::join!(unrelated.close(), owned.close());
}
