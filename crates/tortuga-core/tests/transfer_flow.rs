//! Reproduce stalls, abandoned requests and slow transfers with loopback peers.
mod common;

use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tortuga_core::{
    Engine, Settings,
    create::{CreateRequest, create},
    engine::{AddRequest, TorrentState},
    settings::EncryptionMode,
};

const BLOCK: usize = 16 * 1024;

async fn connect(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut handshake = [0; 68];
    stream.read_exact(&mut handshake).await.unwrap();
    handshake[20..28].fill(0);
    handshake[48..].fill(42);
    stream.write_all(&handshake).await.unwrap();
    // Bitfield (one piece), then Unchoke.
    stream
        .write_all(&[0, 0, 0, 2, 5, 128, 0, 0, 0, 1, 1])
        .await
        .unwrap();
    stream
}

async fn request(stream: &mut TcpStream) -> usize {
    loop {
        let len = stream.read_u32().await.unwrap();
        assert!(len < 1024);
        let mut msg = vec![0; len as usize];
        stream.read_exact(&mut msg).await.unwrap();
        if msg.first() == Some(&6) {
            assert_eq!(len, 13);
            assert_eq!(&msg[1..5], &[0; 4]);
            assert_eq!(&msg[9..13], &(BLOCK as u32).to_be_bytes());
            return u32::from_be_bytes(msg[5..9].try_into().unwrap()) as usize;
        }
    }
}

async fn send_block(stream: &mut TcpStream, offset: usize, data: &[u8]) {
    let mut msg = Vec::with_capacity(BLOCK + 13);
    msg.extend_from_slice(&((BLOCK + 9) as u32).to_be_bytes());
    msg.extend_from_slice(&[7, 0, 0, 0, 0]);
    msg.extend_from_slice(&(offset as u32).to_be_bytes());
    msg.extend_from_slice(&data[offset..offset + BLOCK]);
    stream.write_all(&msg).await.unwrap();
}

enum Interruption {
    Choke,
    Disconnect,
    Stall,
    CorruptPrefix,
    CorruptRetry,
}

async fn single_piece(root: &Path, peer_limit: u32) -> (Arc<Engine>, String, Vec<u8>) {
    let settings = root.join("client/settings.json");
    common::write_settings(&root.join("client"), &root.join("out"), 0);
    let mut config = Settings::load(&settings);
    config.encryption = EncryptionMode::Disable;
    config.utp = false;
    config.peer_limit = peer_limit;
    config.save(&settings).unwrap();
    let client = common::engine(root, "client", 0).await;
    let data = common::data(BLOCK * 8, 9);
    let file = root.join("test.bin");
    std::fs::write(&file, &data).unwrap();
    let torrent = create(
        &client,
        CreateRequest {
            path: file.to_string_lossy().into_owned(),
            piece_length: Some(data.len() as u32),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = client
        .add(AddRequest {
            torrent_base64: Some(torrent.torrent_base64),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    (client, id, data)
}

async fn recover(interruption: Interruption) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (client, id, data) = single_piece(root, 4).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    common::reconnect(&client, &id, &listener.local_addr().unwrap().to_string()).await;
    let mut peer = connect(&listener).await;
    // Drain every request so none can accidentally survive the interruption.
    for offset in (0..data.len()).step_by(BLOCK) {
        assert_eq!(request(&mut peer).await, offset);
    }
    // Out-of-order blocks exercise a hole, not just a contiguous prefix.
    send_block(&mut peer, 2 * BLOCK, &data).await;
    let mut prefix = data[..BLOCK].to_vec();
    let corrupt = matches!(
        interruption,
        Interruption::CorruptPrefix | Interruption::CorruptRetry
    );
    if corrupt {
        prefix[0] ^= 1;
    }
    send_block(&mut peer, 0, &prefix).await;
    let mut stalled_peer = None;
    match interruption {
        Interruption::Choke => {
            peer.write_all(&[0, 0, 0, 1, 0, 0, 0, 0, 1, 1])
                .await
                .unwrap();
        }
        _ => {
            if matches!(interruption, Interruption::Stall) {
                stalled_peer = Some(peer);
            } else {
                drop(peer);
            }
            let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
            common::reconnect(&client, &id, &replacement.local_addr().unwrap().to_string()).await;
            peer = connect(&replacement).await;
        }
    }
    let start = std::time::Instant::now();
    for offset in [1, 3, 4, 5, 6, 7].map(|i| i * BLOCK) {
        assert_eq!(request(&mut peer).await, offset);
        send_block(&mut peer, offset, &data).await;
    }
    if corrupt {
        // The only remaining peer must be able to retry the entire
        // piece, including the previous owner's corrupt block.
        for offset in (0..data.len()).step_by(BLOCK) {
            assert_eq!(request(&mut peer).await, offset);
            if offset == 0 && matches!(interruption, Interruption::CorruptRetry) {
                send_block(&mut peer, offset, &prefix).await;
            } else {
                send_block(&mut peer, offset, &data).await;
            }
        }
    }
    if matches!(interruption, Interruption::CorruptRetry) {
        // A bad full retry must still disconnect the sender.
        let mut buf = [0; 1];
        match peer.read(&mut buf).await {
            Ok(0) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("expected a disconnect after a bad retry, got {result:?}"),
        }
        let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
        common::reconnect(&client, &id, &replacement.local_addr().unwrap().to_string()).await;
        peer = connect(&replacement).await;
        for offset in (0..data.len()).step_by(BLOCK) {
            assert_eq!(request(&mut peer).await, offset);
            send_block(&mut peer, offset, &data).await;
        }
    }
    common::wait(&client, &id, 5, "verified completion", |t| {
        t.state == TorrentState::Seeding
    })
    .await;
    if stalled_peer.is_some() {
        // A read timeout takes 10 seconds. The idle peer should have
        // recovered the piece independently of that timeout.
        assert!(start.elapsed() < Duration::from_secs(8));
    }
    assert_eq!(std::fs::read(root.join("out/test.bin")).unwrap(), data);
    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_handshake_yields_to_a_busy_queue_without_cutting_off_a_live_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let (client, id, data) = single_piece(tmp.path(), 1).await;
    // Hold the sole slot until all other peers are in the queue.
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    common::reconnect(&client, &id, &first.local_addr().unwrap().to_string()).await;
    let (gate, _) = timeout(Duration::from_secs(5), first.accept())
        .await
        .unwrap()
        .unwrap();
    let mut listeners = Vec::new();
    let mut addrs = Vec::new();
    for _ in 0..34 {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.push(tcp.local_addr().unwrap().to_string());
        listeners.push(tcp);
    }
    assert_eq!(client.add_peers(&id, &addrs).unwrap(), addrs.len());
    drop(gate);
    let (mut silent, _) = timeout(Duration::from_secs(5), listeners[0].accept())
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), silent.read_exact(&mut [0; 68]))
        .await
        .unwrap()
        .unwrap();
    // The first connection stays silent. A normal timeout would take 10s.
    let mut live = timeout(Duration::from_secs(7), connect(&listeners[1]))
        .await
        .unwrap();
    // After the handshake the shorter probe deadline must no longer apply.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    timeout(Duration::from_secs(5), async {
        for _ in 0..8 {
            let offset = request(&mut live).await;
            send_block(&mut live, offset, &data).await;
        }
    })
    .await
    .unwrap();
    common::wait(&client, &id, 5, "verified completion", |t| {
        t.state == TorrentState::Seeding
    })
    .await;
    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchoke_refills_the_window_with_only_missing_blocks() {
    timeout(Duration::from_secs(15), recover(Interruption::Choke))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_peers_keep_written_blocks_for_the_next_peer() {
    timeout(Duration::from_secs(15), recover(Interruption::Disconnect))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_prefix_is_discarded_without_losing_the_only_good_peer() {
    timeout(
        Duration::from_secs(15),
        recover(Interruption::CorruptPrefix),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_full_retry_still_disconnects_the_sender() {
    timeout(Duration::from_secs(15), recover(Interruption::CorruptRetry))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spare_peer_can_finish_a_stalled_single_piece_without_speed_history() {
    timeout(Duration::from_secs(15), recover(Interruption::Stall))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sub_block_limits_and_bursty_speed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = root.join("bursty.bin");
    std::fs::write(&file, common::data(4 * BLOCK, 2)).unwrap();
    let seed = common::engine(root, "seed", 8).await;
    let (torrent, peer) = common::seed(&seed, &file, BLOCK as u32).await;
    let client = common::engine(root, "client", 0).await;
    let mut settings = client.settings();
    settings.download_limit = 8;
    client.update_settings(settings).await.unwrap();
    let id = client
        .add(AddRequest {
            torrent_base64: Some(torrent.torrent_base64),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    common::reconnect(&client, &id, &peer).await;
    common::wait(&client, &id, 10, "first block", |t| t.down_speed > 0).await;
    // One 16 KiB block every two seconds. The old half-second estimate
    // disappeared between blocks.
    for _ in 0..13 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let state = client.state();
        assert!(state.session.down_speed > 0);
        assert_eq!(state.session.down_speed, state.torrents[0].down_speed);
    }
    common::wait(&client, &id, 12, "limited completion", |t| {
        t.state == TorrentState::Seeding
    })
    .await;
    client.pause(&id).await.unwrap();
    assert_eq!(client.state().session.down_speed, 0);
    client.shutdown().await;
    seed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_block_keeps_the_peer_alive_and_removing_the_limit_wakes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (client, id, data) = single_piece(tmp.path(), 1).await;
    let mut settings = client.settings();
    settings.download_limit = 1;
    client.update_settings(settings.clone()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    common::reconnect(&client, &id, &listener.local_addr().unwrap().to_string()).await;
    let mut peer = timeout(Duration::from_secs(5), connect(&listener))
        .await
        .unwrap();

    timeout(Duration::from_secs(26), async {
        let first = request(&mut peer).await;
        assert_eq!(first, 0);
        let start = tokio::time::Instant::now();
        send_block(&mut peer, first, &data).await;
        // At 1 KiB/s a 16 KiB block takes longer than the 10s read timeout.
        // A keepalive must reach the remote while the local client waits.
        let keepalive = timeout(Duration::from_secs(9), peer.read_u32())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(keepalive, 0);
        let second = request(&mut peer).await;
        assert_eq!(second, BLOCK);
        assert!(start.elapsed() >= Duration::from_secs(15));
        send_block(&mut peer, second, &data).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        settings.download_limit = 0;
        client.update_settings(settings).await.unwrap();
        timeout(Duration::from_secs(4), async {
            for index in 2..8 {
                let next = request(&mut peer).await;
                assert_eq!(next, index * BLOCK);
                send_block(&mut peer, next, &data).await;
            }
        })
        .await
        .unwrap();
    })
    .await
    .unwrap();
    common::wait(&client, &id, 5, "complete after removing limit", |t| {
        t.state == TorrentState::Seeding
    })
    .await;
    assert_eq!(
        std::fs::read(tmp.path().join("out/test.bin")).unwrap(),
        data
    );
    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_upload_does_not_time_out_either_end() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("slow-upload.bin");
    let data = common::data(2 * BLOCK, 42);
    std::fs::write(&file, &data).unwrap();
    let seed = common::engine(tmp.path(), "seed", 1).await;
    let (torrent, peer) = common::seed(&seed, &file, (2 * BLOCK) as u32).await;
    let client = common::engine(tmp.path(), "client", 0).await;
    let id = client
        .add(AddRequest {
            torrent_base64: Some(torrent.torrent_base64),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    let start = tokio::time::Instant::now();
    common::reconnect(&client, &id, &peer).await;
    common::wait(&client, &id, 24, "slow upload", |t| {
        t.state == TorrentState::Seeding
    })
    .await;
    assert!(start.elapsed() >= Duration::from_secs(15));
    assert_eq!(
        std::fs::read(tmp.path().join("client-dl/slow-upload.bin")).unwrap(),
        data
    );
    client.shutdown().await;
    seed.shutdown().await;
}
