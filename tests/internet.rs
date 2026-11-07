#![allow(clippy::unwrap_used)]

use std::{net::TcpListener, time::Duration};

use libp2p::Multiaddr;
use lira_clean::{
    internet::{
        Invite,
        routing::{Settings, run_public_node},
    },
    room::{Command, Conversation, Handle, Node, Snapshot},
    wire::Content,
};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};

async fn snapshot(handle: &Handle, group: &str) -> Snapshot {
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::Snapshot(
            Conversation {
                group: Some(group.to_owned()),
                channel: None,
            },
            reply,
        ))
        .await
        .unwrap();
    result.await.unwrap()
}

async fn join(handle: &Handle, invite: Invite) {
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::JoinInternet(invite, reply))
        .await
        .unwrap();
    assert!(result.await.unwrap().is_ok());
}

#[tokio::test]
async fn internet_only_startup_has_no_local_group_and_rejects_legacy_creation() {
    use lira_clean::room::GroupInfo;
    let data = tempfile::tempdir().unwrap();
    let open = || {
        Node::with_internet(
            "sala-local-antiga".into(),
            "Mika".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            Some(data.path()),
            Some(Settings::default()),
        )
        .unwrap()
    };
    let (node, handle) = open();
    let node = node.require_internet_groups(None).unwrap();
    let task = tokio::spawn(node.run());
    let initial = snapshot(&handle, "sala-local-antiga").await;
    assert_eq!(initial.groups.len(), 1);
    assert_eq!(initial.groups[0].name, "Meu grupo");
    assert!(initial.room.starts_with("internet/"));
    assert!(
        initial
            .groups
            .iter()
            .all(|group| group.code.starts_with("internet/"))
    );
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::AddGroup(
            GroupInfo {
                code: "local".into(),
                name: "Local".into(),
            },
            reply,
        ))
        .await
        .unwrap();
    assert!(result.await.unwrap().is_err());
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::CopyInvite(initial.room.clone(), reply))
        .await
        .unwrap();
    assert_eq!(
        Invite::parse(&result.await.unwrap().unwrap())
            .unwrap()
            .group_id(),
        initial.room
    );
    let another = Invite::create("Amigos").unwrap();
    let another_id = another.group_id();
    join(&handle, another).await;
    task.abort();
    let _ = task.await;
    drop(handle);
    let (node, handle) = open();
    let node = node.require_internet_groups(None).unwrap();
    let task = tokio::spawn(node.run());
    let restored = snapshot(&handle, "").await;
    assert_eq!(restored.room, initial.room);
    assert_eq!(restored.local.id, initial.local.id);
    assert_eq!(restored.groups.len(), 2);
    assert!(restored.groups.iter().any(|group| group.code == another_id));
    assert!(
        restored
            .groups
            .iter()
            .all(|group| group.code.starts_with("internet/"))
    );
    task.abort();
}

#[tokio::test]
async fn leaving_groups_persists_and_replaces_the_last_group_without_deleting_other_members() {
    let data = tempfile::tempdir().unwrap();
    let open = || {
        let (node, handle) = Node::with_internet(
            "legacy".into(),
            "Mika".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            Some(data.path()),
            Some(Settings::default()),
        )
        .unwrap();
        (node.require_internet_groups(None).unwrap(), handle)
    };
    let (node, handle) = open();
    let task = tokio::spawn(node.run());
    let original = snapshot(&handle, "").await;
    let shared = Invite::create("Grupo compartilhado").unwrap();
    let shared_id = shared.group_id();
    join(&handle, shared.clone()).await;
    let (friend, friend_handle) = Node::with_internet(
        "legacy".into(),
        "Nara".into(),
        false,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        vec![],
        None,
        Some(Settings::default()),
    )
    .unwrap();
    let friend = friend.require_internet_groups(Some(shared)).unwrap();
    let friend_task = tokio::spawn(friend.run());
    for group in [&shared_id, &original.room] {
        let (reply, result) = oneshot::channel();
        handle
            .send(Command::LeaveGroup(group.clone(), reply))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_ok());
        assert!(
            !snapshot(&handle, "")
                .await
                .groups
                .iter()
                .any(|entry| &entry.code == group)
        );
        let (reply, result) = oneshot::channel();
        handle
            .send(Command::CopyInvite(group.clone(), reply))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_none());
    }
    let fresh = snapshot(&handle, "").await;
    assert_eq!(fresh.groups.len(), 1);
    assert_eq!(fresh.groups[0].name, "Meu grupo");
    assert_ne!(fresh.room, original.room);
    assert_ne!(fresh.room, shared_id);
    assert_eq!(snapshot(&friend_handle, "").await.room, shared_id);
    task.abort();
    let _ = task.await;
    drop(handle);
    let (node, handle) = open();
    let task = tokio::spawn(node.run());
    let restored = snapshot(&handle, "").await;
    assert_eq!(restored.room, fresh.room);
    assert_eq!(restored.local.id, original.local.id);
    assert_eq!(restored.groups.len(), 1);
    task.abort();
    friend_task.abort();
}

#[tokio::test]
async fn invite_discovers_a_peer_through_dht_and_delivers_encrypted_chat_over_relay() {
    let data = tempfile::tempdir().unwrap();
    let relay_data = data.path().join("relay");
    let (store, key) = lira_clean::social::Store::open(Some(&relay_data), "relay".into()).unwrap();
    let peer = key.public().to_peer_id();
    drop(store);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let listen: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap();
    let address: Multiaddr = format!("{listen}/p2p/{peer}").parse().unwrap();
    let relay = tokio::spawn(async move {
        run_public_node(&relay_data, vec![listen], vec![], Settings::default()).await
    });
    sleep(Duration::from_millis(100)).await;
    let backup_data = data.path().join("backup");
    let (backup_store, backup_key) =
        lira_clean::social::Store::open(Some(&backup_data), "backup".into()).unwrap();
    let backup_peer = backup_key.public().to_peer_id();
    drop(backup_store);
    let backup_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let backup_listen: Multiaddr = format!("/ip4/127.0.0.1/tcp/{backup_port}").parse().unwrap();
    let backup_address: Multiaddr = format!("{backup_listen}/p2p/{backup_peer}")
        .parse()
        .unwrap();
    let backup_seeds = Settings::new(vec![address.clone()]).unwrap();
    let backup = tokio::spawn(async move {
        run_public_node(&backup_data, vec![backup_listen], vec![], backup_seeds).await
    });
    let settings = Settings::new(vec![address, backup_address])
        .unwrap()
        .with_relay_only();
    let (alice, alice_handle) = Node::with_internet(
        "local".into(),
        "Alice".into(),
        false,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        vec![],
        Some(&data.path().join("alice")),
        Some(settings.clone()),
    )
    .unwrap();
    let (bob, bob_handle) = Node::with_internet(
        "local".into(),
        "Bob".into(),
        false,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        vec![],
        Some(&data.path().join("bob")),
        Some(settings),
    )
    .unwrap();
    let alice = tokio::spawn(alice.run());
    let bob = tokio::spawn(bob.run());
    let invite = Invite::create("Amigos pela internet").unwrap();
    let group = invite.group_id();
    join(&alice_handle, invite.clone()).await;
    join(&bob_handle, Invite::parse(&invite.link()).unwrap()).await;
    timeout(Duration::from_secs(45), async {
        loop {
            let alice = snapshot(&alice_handle, &group).await;
            let bob = snapshot(&bob_handle, &group).await;
            if alice.members.iter().any(|member| member.id == bob.local.id)
                && bob.members.iter().any(|member| member.id == alice.local.id)
            {
                assert_eq!(alice.internet_status, Some("Conectado via relay"));
                assert_eq!(bob.internet_status, Some("Conectado via relay"));
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    relay.abort();
    let _ = relay.await;
    timeout(Duration::from_secs(45), async {
        loop {
            let (reply, result) = oneshot::channel();
            alice_handle
                .send(Command::Send(
                    Conversation {
                        group: Some(group.clone()),
                        channel: None,
                    },
                    Content::text("Mensagem após queda do primeiro relay"),
                    reply,
                ))
                .await
                .unwrap();
            let _ = result.await;
            if snapshot(&bob_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "Mensagem após queda do primeiro relay")
            {
                break;
            }
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .unwrap();
    let (reply, result) = oneshot::channel();
    alice_handle
        .send(Command::Send(
            Conversation {
                group: Some(group.clone()),
                channel: None,
            },
            Content::text("Olá pelo relay"),
            reply,
        ))
        .await
        .unwrap();
    assert!(result.await.unwrap().is_ok());
    timeout(Duration::from_secs(10), async {
        loop {
            if snapshot(&bob_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "Olá pelo relay")
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    backup.abort();
    let _ = backup.await;
    sleep(Duration::from_secs(2)).await;
    let backup_data = data.path().join("backup");
    let backup_listen = format!("/ip4/127.0.0.1/tcp/{backup_port}").parse().unwrap();
    let backup = tokio::spawn(async move {
        run_public_node(
            &backup_data,
            vec![backup_listen],
            vec![],
            Settings::default(),
        )
        .await
    });
    timeout(Duration::from_secs(45), async {
        loop {
            assert!(
                !alice.is_finished() && !bob.is_finished(),
                "O cliente encerrou durante a queda dos relays."
            );
            let (reply, result) = oneshot::channel();
            alice_handle
                .send(Command::Send(
                    Conversation {
                        group: Some(group.clone()),
                        channel: None,
                    },
                    Content::text("Mensagem após reiniciar o último relay"),
                    reply,
                ))
                .await
                .unwrap();
            let _ = result.await;
            if snapshot(&bob_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "Mensagem após reiniciar o último relay")
            {
                break;
            }
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .unwrap();
    let saved = std::fs::read_to_string(data.path().join("alice/profile.json")).unwrap();
    assert!(saved.contains("internet_groups"));
    assert!(
        !snapshot(&bob_handle, "local")
            .await
            .messages
            .iter()
            .any(|message| message.content.text == "Olá pelo relay")
    );
    alice.abort();
    bob.abort();
    backup.abort();
}

#[test]
fn malformed_invites_are_rejected() {
    assert!(Invite::parse("lira://join/v1/AAAA").is_err());
    assert!(Invite::parse("sala-publica").is_err());
    let invite = Invite::create("Sala").unwrap();
    assert_eq!(
        Invite::parse(&invite.link()).unwrap().group_id(),
        invite.group_id()
    );
    assert!(Invite::create("\n").is_err());
}

#[tokio::test]
async fn internet_invite_prefers_direct_quic_when_both_peers_are_reachable() {
    let data = tempfile::tempdir().unwrap();
    let relay_data = data.path().join("relay");
    let (store, key) = lira_clean::social::Store::open(Some(&relay_data), "relay".into()).unwrap();
    let relay_peer = key.public().to_peer_id();
    drop(store);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let relay = tokio::spawn(async move {
        run_public_node(
            &relay_data,
            vec![format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()],
            vec![],
            Settings::default(),
        )
        .await
    });
    sleep(Duration::from_millis(100)).await;
    let settings = Settings::new(vec![
        format!("/ip4/127.0.0.1/tcp/{port}/p2p/{relay_peer}")
            .parse()
            .unwrap(),
    ])
    .unwrap();
    let invite = Invite::create("Direto pela internet").unwrap();
    let group = invite.group_id();
    let mut peers = Vec::new();
    for name in ["Alice", "Bob"] {
        let (node, handle) = Node::with_internet(
            "local".into(),
            name.into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(settings.clone()),
        )
        .unwrap();
        let task = tokio::spawn(node.run());
        join(&handle, invite.clone()).await;
        peers.push((handle, task));
    }
    timeout(Duration::from_secs(30), async {
        loop {
            let alice = snapshot(&peers[0].0, &group).await;
            let bob = snapshot(&peers[1].0, &group).await;
            if alice.members.iter().any(|member| member.id == bob.local.id)
                && bob.members.iter().any(|member| member.id == alice.local.id)
                && alice.internet_status == Some("Conectado diretamente")
                && bob.internet_status == Some("Conectado diretamente")
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    for (_, task) in peers {
        task.abort();
    }
    relay.abort();
}

#[test]
fn bootstrap_rejects_invalid_signatures_expired_catalogs_and_revision_rollback() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use lira_clean::internet::bootstrap::{Bootstrap, Catalog, Manifest, PublicNode};
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let public_key = URL_SAFE_NO_PAD.encode(key.public_key().as_ref());
    let peer = libp2p::identity::Keypair::generate_ed25519()
        .public()
        .to_peer_id();
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let mut catalog = Catalog {
        version: 1,
        revision: 2,
        expires,
        nodes: vec![PublicNode {
            peer_id: peer.to_string(),
            addresses: vec![format!("/ip4/8.8.8.8/tcp/443/p2p/{peer}").parse().unwrap()],
            roles: vec!["bootstrap".into(), "relay".into(), "media".into()],
        }],
    };
    let sign = |catalog: &Catalog| {
        let data = serde_json::to_vec(catalog).unwrap();
        Manifest {
            payload: URL_SAFE_NO_PAD.encode(&data),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&data).as_ref()),
        }
    };
    let valid = sign(&catalog);
    assert_eq!(valid.verify(&public_key).unwrap().revision, 2);
    let mut tampered = valid.clone();
    tampered.signature = URL_SAFE_NO_PAD.encode([0; 64]);
    assert!(tampered.verify(&public_key).is_err());
    assert!(valid.verify(&URL_SAFE_NO_PAD.encode([0; 32])).is_err());
    let data = tempfile::tempdir().unwrap();
    let config = data.path().join("config.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({"public_key": public_key, "manifest": valid}))
            .unwrap(),
    )
    .unwrap();
    let mut bootstrap = Bootstrap::load(data.path(), Some(&config)).unwrap();
    assert_eq!(bootstrap.media_nodes, vec![peer]);
    catalog.revision = 1;
    assert!(bootstrap.accept(sign(&catalog)).is_err());
    catalog.revision = 3;
    catalog.expires = 1;
    assert!(bootstrap.accept(sign(&catalog)).is_err());
    bootstrap.save(data.path()).unwrap();
    let offline = Bootstrap::load(data.path(), Some(&config)).unwrap();
    assert_eq!(offline.revision, 2);
    assert_eq!(offline.addresses, bootstrap.addresses);
}

#[cfg(feature = "native-media")]
#[test]
fn live_tree_keeps_fanout_at_three_for_thirty_two_viewers_and_reassigns_branches() {
    use lira_clean::internet::live::Tree;
    let source = libp2p::identity::Keypair::generate_ed25519()
        .public()
        .to_peer_id();
    let mut tree = Tree::new(source);
    let viewers: Vec<_> = (0..32)
        .map(|_| {
            libp2p::identity::Keypair::generate_ed25519()
                .public()
                .to_peer_id()
        })
        .collect();
    let mut paths = Vec::new();
    for &viewer in &viewers {
        paths.push(tree.assign(viewer, true).unwrap());
    }
    let mut children = std::collections::BTreeMap::new();
    for path in &paths {
        let parent = path[path.len() - 2];
        *children.entry(parent).or_insert(0) += 1;
        assert_eq!(path[0], source);
    }
    assert!(children.values().all(|count| *count <= 3));
    tree.remove(viewers[0]);
    for &viewer in &viewers[1..] {
        assert!(tree.assign(viewer, true).is_some());
    }
}

#[cfg(feature = "native-media")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_live_reaches_thirty_two_viewers_through_cooperating_peers() {
    use lira_clean::internet::live::Hub;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };
    let invite = Invite::create("Live com trinta e dois espectadores").unwrap();
    let data = tempfile::tempdir().unwrap();
    let relay_data = data.path().join("media-relay");
    let (store, key) = lira_clean::social::Store::open(Some(&relay_data), "relay".into()).unwrap();
    let relay_peer = key.public().to_peer_id();
    drop(store);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let relay_address: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}/p2p/{relay_peer}")
        .parse()
        .unwrap();
    let relay = tokio::spawn(async move {
        // Thirty-three group members can open over 1,000 simultaneous circuits
        // during discovery/reparenting, including both directions of pending dials.
        let mut capacity = lira_clean::internet::routing::relay_config();
        capacity.max_circuits = 2048;
        capacity.max_circuits_per_peer = 128;
        // All 33 computers share 127.0.0.1 in this fixture. Production's per-IP
        // abuse limits must not turn media recovery into a loopback quota test.
        capacity.circuit_src_rate_limiters.clear();
        capacity.reservation_rate_limiters.clear();
        lira_clean::internet::routing::run_public_node_configured(
            &relay_data,
            vec![format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()],
            vec![],
            Settings::default(),
            true,
            capacity,
        )
        .await
    });
    sleep(Duration::from_millis(100)).await;
    let settings = Settings::new(vec![relay_address])
        .unwrap()
        .with_relay_only();
    let (source, handle) = Node::with_internet(
        "live".into(),
        "Fonte".into(),
        false,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        vec![],
        None,
        Some(settings.clone()),
    )
    .unwrap();
    let source_peer = source.native_identity().public().to_peer_id();
    let source_hub = Arc::new(
        Hub::new(
            &tokio::runtime::Handle::current(),
            source.native_identity(),
            source.native_streams(),
            false,
        )
        .unwrap(),
    );
    source_hub.set_public_forwarders(vec![relay_peer]);
    let source_task = tokio::spawn(source.run());
    join(&handle, invite.clone()).await;
    let session = "a".repeat(32);
    source_hub.begin(&session, invite.clone());
    let expected = b"quadro de video cifrado".to_vec();
    let publisher = tokio::spawn({
        let hub = source_hub.clone();
        let session = session.clone();
        let expected = expected.clone();
        async move {
            let mut sequence = 0;
            loop {
                hub.publish(&session, 3, sequence, &expected).unwrap();
                sequence += 1;
                sleep(Duration::from_millis(30)).await;
            }
        }
    });
    let mut viewers = Vec::new();
    for index in 0..32 {
        let (node, handle) = Node::with_internet(
            "live".into(),
            format!("Viewer {index}"),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(settings.clone()),
        )
        .unwrap();
        let hub = Hub::new(
            &tokio::runtime::Handle::current(),
            node.native_identity(),
            node.native_streams(),
            true,
        )
        .unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let received = count.clone();
        let expected = expected.clone();
        let stop = hub.subscribe(
            &tokio::runtime::Handle::current(),
            source_peer,
            session.clone(),
            3,
            invite.clone(),
            Arc::new(move |bytes| {
                if !bytes.is_empty() {
                    assert_eq!(bytes, expected);
                    received.fetch_add(1, Relaxed);
                }
            }),
        );
        let task = tokio::spawn(node.run());
        join(&handle, invite.clone()).await;
        viewers.push((hub, handle, task, count, stop));
        // Admit viewers through the real media path before adding the next one.
        // Starting 33 DHT joins at once measures a bootstrap storm instead of fanout.
        timeout(Duration::from_secs(30), async {
            loop {
                if viewers.last().unwrap().3.load(Relaxed) > 2 {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|error| panic!("Viewer {index} did not receive live media: {error}"));
    }
    let loaded: Vec<_> = viewers
        .iter()
        .map(|(_, _, _, count, _)| count.load(Relaxed))
        .collect();
    timeout(Duration::from_secs(60), async {
        loop {
            if viewers
                .iter()
                .zip(&loaded)
                .all(|((_, _, _, count, _), before)| count.load(Relaxed) > before + 2)
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}: received {:?}; tasks finished {:?}",
            viewers
                .iter()
                .map(|(_, _, _, count, _)| count.load(Relaxed))
                .collect::<Vec<_>>(),
            viewers
                .iter()
                .map(|(_, _, task, _, _)| task.is_finished())
                .collect::<Vec<_>>()
        )
    });
    assert!(source_hub.forwarding_children() <= 3);
    assert!(
        viewers
            .iter()
            .all(|(hub, _, _, _, _)| hub.forwarding_children() <= 3)
    );
    let parent = viewers
        .iter()
        .position(|(hub, _, _, _, _)| hub.forwarding_children() > 0)
        .unwrap();
    let (hub, _handle, task, _count, stop) = viewers.remove(parent);
    stop.send_replace(true);
    drop(hub);
    task.abort();
    let before: Vec<_> = viewers
        .iter()
        .map(|(_, _, _, count, _)| count.load(Relaxed))
        .collect();
    timeout(Duration::from_secs(60), async {
        loop {
            if viewers
                .iter()
                .zip(&before)
                .all(|((_, _, _, count, _), before)| count.load(Relaxed) > before + 2)
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "Live did not recover after forwarder departure: {error}; before {before:?}; after {:?}",
            viewers.iter().map(|(_, _, _, count, _)| count.load(Relaxed)).collect::<Vec<_>>()
        )
    });
    publisher.abort();
    source_task.abort();
    relay.abort();
    for (_, _, task, _, stop) in viewers {
        stop.send_replace(true);
        task.abort();
    }
}
