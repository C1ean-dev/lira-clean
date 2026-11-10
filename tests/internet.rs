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

async fn copy_invite(handle: &Handle, group: &str) -> String {
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::CopyInvite(group.to_owned(), reply))
        .await
        .unwrap();
    result.await.unwrap().unwrap()
}

async fn wait_members(handle: &Handle, group: &str, names: &[&str]) {
    timeout(Duration::from_secs(25), async {
        loop {
            let view = snapshot(handle, group).await;
            if names
                .iter()
                .all(|name| view.members.iter().any(|member| member.name == *name))
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_relay_discovered_from_a_cached_catalog_and_invite_survives_catalog_outage() {
    use lira_clean::internet::directory::{Advertisement, Document};
    let data = tempfile::tempdir().unwrap();
    let relay_data = data.path().join("ws-relay");
    let (store, key) =
        lira_clean::social::Store::open(Some(&relay_data), "WS relay".into()).unwrap();
    let peer = key.public().to_peer_id();
    drop(store);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let listen: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}/ws").parse().unwrap();
    let address: Multiaddr = format!("{listen}/p2p/{peer}").parse().unwrap();
    let record = Advertisement::sign(&key, vec![address], true, true).unwrap();
    let alice_data = data.path().join("alice");
    std::fs::create_dir_all(&alice_data).unwrap();
    std::fs::write(
        alice_data.join("p2p-catalog-cache.json"),
        serde_json::to_vec(&Document {
            version: 1,
            nodes: vec![record],
            sources: vec![],
        })
        .unwrap(),
    )
    .unwrap();
    let server_path = relay_data.clone();
    let server_listen = listen.clone();
    let server = tokio::spawn(async move {
        run_public_node(
            &server_path,
            vec![server_listen],
            vec![],
            Settings::default(),
        )
        .await
    });
    let open = |name: &str, path: &std::path::Path| {
        Node::with_internet(
            "legacy".into(),
            name.into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            Some(path),
            Some(Settings::default().with_relay_only()),
        )
        .unwrap()
    };
    let (alice, alice_handle) = open("Alice", &alice_data);
    let alice = alice.require_internet_groups(None).unwrap();
    let alice = tokio::spawn(alice.run());
    let group = snapshot(&alice_handle, "").await.room;
    let invite = copy_invite(&alice_handle, &group).await;
    assert!(invite.starts_with("lira://join/v3/"));
    let bob_data = data.path().join("bob");
    let (bob, bob_handle) = open("Bob", &bob_data);
    let bob = bob
        .require_internet_groups(Some(Invite::parse(&invite).unwrap()))
        .unwrap();
    let bob = tokio::spawn(bob.run());
    wait_members(&alice_handle, &group, &["Bob"]).await;
    assert_eq!(
        snapshot(&alice_handle, &group).await.internet_status,
        Some("Conectado via relay")
    );
    assert!(bob_data.join("p2p-catalog-cache.json").exists());
    let send = |handle: Handle, group: String, text: &'static str| async move {
        let (reply, result) = oneshot::channel();
        handle
            .send(Command::Send(
                Conversation {
                    group: Some(group),
                    channel: None,
                },
                Content::text(text),
                reply,
            ))
            .await
            .unwrap();
        let _ = result.await;
    };
    send(
        alice_handle.clone(),
        group.clone(),
        "WS sem catálogo central",
    )
    .await;
    timeout(Duration::from_secs(10), async {
        loop {
            if snapshot(&bob_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "WS sem catálogo central")
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
    let server = tokio::spawn(async move {
        run_public_node(&relay_data, vec![listen], vec![], Settings::default()).await
    });
    timeout(Duration::from_secs(45), async {
        loop {
            send(alice_handle.clone(), group.clone(), "WS voltou").await;
            if snapshot(&bob_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "WS voltou")
            {
                break;
            }
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .unwrap();
    alice.abort();
    bob.abort();
    server.abort();
}

#[tokio::test]
async fn room_host_invite_connects_without_bootstrap_or_mdns_and_survives_the_creator() {
    let open = |name: &str| {
        Node::with_internet(
            "legacy".into(),
            name.into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(Settings::default()),
        )
        .unwrap()
    };
    let (alice, alice_handle) = open("Alice");
    let alice = alice.require_internet_groups(None).unwrap();
    let alice_task = tokio::spawn(alice.run());
    let group = snapshot(&alice_handle, "").await.room;
    let link = timeout(Duration::from_secs(5), async {
        loop {
            let link = copy_invite(&alice_handle, &group).await;
            if link.starts_with("lira://join/v2/") || link.starts_with("lira://join/v3/") {
                break link;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let (bob, bob_handle) = open("Bob");
    let bob = bob
        .require_internet_groups(Some(Invite::parse(&link).unwrap()))
        .unwrap();
    let bob_task = tokio::spawn(bob.run());
    wait_members(&bob_handle, &group, &["Alice"]).await;
    assert_eq!(
        snapshot(&bob_handle, &group).await.internet_status,
        Some("Conectado diretamente")
    );
    let replacement = copy_invite(&bob_handle, &group).await;
    alice_task.abort();
    let _ = alice_task.await;
    let (carol, carol_handle) = open("Carol");
    let carol = carol
        .require_internet_groups(Some(Invite::parse(&replacement).unwrap()))
        .unwrap();
    let carol_task = tokio::spawn(carol.run());
    wait_members(&carol_handle, &group, &["Bob"]).await;
    wait_members(&bob_handle, &group, &["Carol"]).await;
    timeout(Duration::from_secs(10), async {
        loop {
            let (reply, result) = oneshot::channel();
            bob_handle
                .send(Command::Send(
                    Conversation {
                        group: Some(group.clone()),
                        channel: None,
                    },
                    Content::text("O grupo continua sem o criador"),
                    reply,
                ))
                .await
                .unwrap();
            assert!(result.await.unwrap().is_ok());
            if snapshot(&carol_handle, &group)
                .await
                .messages
                .iter()
                .any(|message| message.content.text == "O grupo continua sem o criador")
            {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap();
    bob_task.abort();
    carol_task.abort();
}

#[cfg(feature = "native-media")]
#[tokio::test]
async fn room_host_relays_authenticated_members_but_denies_an_unrelated_participant() {
    use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
    let (host, host_handle) = Node::with_internet(
        "legacy".into(),
        "Host".into(),
        false,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        vec![],
        None,
        Some(Settings::default()),
    )
    .unwrap();
    let host = host.require_internet_groups(None).unwrap();
    let host_task = tokio::spawn(host.run());
    let group = snapshot(&host_handle, "").await.room;
    let address: Multiaddr = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(address) = snapshot(&host_handle, &group)
                .await
                .addresses
                .iter()
                .find(|address| address.contains("/tcp/"))
            {
                break address.parse().unwrap();
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let invite = Invite::parse(&copy_invite(&host_handle, &group).await).unwrap();
    let open = |name: &str| {
        Node::with_internet(
            "legacy".into(),
            name.into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(
                Settings::new(vec![address.clone()])
                    .unwrap()
                    .with_relay_only(),
            ),
        )
        .unwrap()
    };
    let (bob, bob_handle) = open("Bob");
    let mut bob_streams = bob.native_streams();
    let bob = bob.require_internet_groups(Some(invite.clone())).unwrap();
    let bob_task = tokio::spawn(bob.run());
    let (carol, carol_handle) = open("Carol");
    let mut carol_streams = carol.native_streams();
    let protocol = libp2p::StreamProtocol::new("/lira/test/room-host/1");
    let mut incoming = carol_streams.accept(protocol.clone()).unwrap();
    let carol = carol.require_internet_groups(Some(invite.clone())).unwrap();
    let carol_task = tokio::spawn(carol.run());
    let (outsider, outsider_handle) = open("Outsider");
    let outsider = outsider.require_internet_groups(None).unwrap();
    let outsider_task = tokio::spawn(outsider.run());
    wait_members(&host_handle, &group, &["Bob", "Carol"]).await;
    let carol_id = snapshot(&carol_handle, &group)
        .await
        .local
        .id
        .parse()
        .unwrap();
    let receive = tokio::spawn(async move {
        let (_, mut stream) = timeout(Duration::from_secs(45), incoming.next())
            .await
            .unwrap()
            .unwrap();
        let mut payload = vec![0; 15];
        stream.read_exact(&mut payload).await.unwrap();
        assert_eq!(payload, b"relay pelo host");
    });
    timeout(Duration::from_secs(45), async {
        loop {
            if let Ok(mut stream) = bob_streams.open_stream(carol_id, protocol.clone()).await {
                stream.write_all(b"relay pelo host").await.unwrap();
                stream.close().await.unwrap();
                break;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    receive.await.unwrap();
    assert!(
        snapshot(&bob_handle, &group)
            .await
            .addresses
            .iter()
            .any(|address| address.contains("/p2p-circuit"))
    );
    assert!(
        snapshot(&outsider_handle, "")
            .await
            .addresses
            .iter()
            .all(|address| !address.contains("/p2p-circuit"))
    );
    // The same identity gains relay access only after proving room membership.
    join(&outsider_handle, invite).await;
    timeout(Duration::from_secs(25), async {
        loop {
            if snapshot(&outsider_handle, &group)
                .await
                .addresses
                .iter()
                .any(|address| address.contains("/p2p-circuit"))
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    for task in [host_task, bob_task, carol_task, outsider_task] {
        task.abort();
    }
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
        "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap(),
        vec![],
        Some(&data.path().join("alice")),
        Some(settings.clone()),
    )
    .unwrap();
    let (bob, bob_handle) = Node::with_internet(
        "local".into(),
        "Bob".into(),
        false,
        "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap(),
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
    live_distribution(32, true).await;
}

#[cfg(feature = "native-media")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_live_falls_back_to_streams_without_disconnecting_children() {
    live_distribution(4, false).await;
}

#[cfg(feature = "native-media")]
async fn live_distribution(viewer_count: usize, public_forwarder: bool) {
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
    if public_forwarder {
        source_hub.set_public_forwarders(vec![relay_peer]);
    }
    let source_task = tokio::spawn(source.run());
    join(&handle, invite.clone()).await;
    let session = "a".repeat(32);
    source_hub.begin(&session, invite.clone());
    let expected = [
        b"audio cifrado".as_slice(),
        b"quadro de video cifrado".as_slice(),
    ];
    let publisher = tokio::spawn({
        let hub = source_hub.clone();
        let session = session.clone();
        async move {
            let mut sequence = 0;
            loop {
                for (index, payload) in expected.iter().enumerate() {
                    hub.publish(&session, 2 + index as u8, sequence, payload)
                        .unwrap();
                }
                hub.publish(&session, 4, sequence, b"camada temporal comprimida")
                    .unwrap();
                sequence += 1;
                sleep(Duration::from_millis(30)).await;
            }
        }
    });
    let received = |counts: &[AtomicUsize; 2]| counts.each_ref().map(|count| count.load(Relaxed));
    let advanced = |counts: &[AtomicUsize; 2], before: [usize; 2]| {
        received(counts)
            .into_iter()
            .zip(before)
            .all(|(now, old)| now > old + 2)
    };
    let mut viewers = Vec::new();
    for index in 0..viewer_count {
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
        let counts = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        // Joining in a different track order must still share the same branch.
        let stops = if index % 2 == 0 { [0, 1] } else { [1, 0] }.map(|track| {
            let counts = counts.clone();
            hub.subscribe(
                &tokio::runtime::Handle::current(),
                source_peer,
                session.clone(),
                2 + track as u8,
                invite.clone(),
                Arc::new(move |bytes| {
                    if !bytes.is_empty() {
                        assert_eq!(bytes, expected[track]);
                        counts[track].fetch_add(1, Relaxed);
                    }
                }),
            )
        });
        let task = tokio::spawn(node.run());
        join(&handle, invite.clone()).await;
        viewers.push((hub, handle, task, counts, stops));
        // Admit viewers through the real media path before adding the next one.
        // Starting 33 DHT joins at once measures a bootstrap storm instead of fanout.
        timeout(Duration::from_secs(30), async {
            loop {
                if advanced(&viewers.last().unwrap().3, [0, 0]) {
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
        .map(|(_, _, _, counts, _)| received(counts))
        .collect();
    timeout(Duration::from_secs(60), async {
        loop {
            if viewers
                .iter()
                .zip(&loaded)
                .all(|((_, _, _, counts, _), before)| advanced(counts, *before))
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
                .map(|(_, _, _, counts, _)| received(counts))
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
    if !public_forwarder {
        assert!(
            viewers
                .iter()
                .all(|(hub, _, _, _, _)| hub.datagram_tracks() == 2)
        );
        assert_eq!(source_hub.forwarding_children(), 3);
        // The fourth viewer is behind a forwarder. Only its path should open
        // the enhancement lane, without taking another child slot anywhere.
        let selected = &viewers[3];
        let enhanced = Arc::new(AtomicUsize::new(0));
        let count = enhanced.clone();
        let enhancement_stop = selected.0.subscribe(
            &tokio::runtime::Handle::current(),
            source_peer,
            session.clone(),
            4,
            invite.clone(),
            Arc::new(move |bytes| {
                if !bytes.is_empty() {
                    assert_eq!(bytes, b"camada temporal comprimida");
                    count.fetch_add(1, Relaxed);
                }
            }),
        );
        timeout(Duration::from_secs(15), async {
            while enhanced.load(Relaxed) < 3 {
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            viewers
                .iter()
                .filter(|(hub, _, _, _, _)| hub.datagram_tracks() == 3)
                .count(),
            2
        );
        assert_eq!(source_hub.forwarding_children(), 3);
        enhancement_stop.send_replace(true);
        timeout(Duration::from_secs(10), async {
            while viewers
                .iter()
                .any(|(hub, _, _, _, _)| hub.datagram_tracks() != 2)
            {
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!("Unused enhancement must stop along the whole route: {error}")
        });
        assert_eq!(source_hub.forwarding_children(), 3);
        source_hub.set_datagrams(false);
        for (hub, _, _, _, _) in &viewers {
            hub.set_datagrams(false);
        }
        let before: Vec<_> = viewers
            .iter()
            .map(|(_, _, _, counts, _)| received(counts))
            .collect();
        timeout(Duration::from_secs(15), async {
            loop {
                if viewers
                    .iter()
                    .zip(&before)
                    .all(|((hub, _, _, counts, _), before)| {
                        hub.datagram_tracks() == 0 && advanced(counts, *before)
                    })
                {
                    break;
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!("Both tracks must continue by stream after disabling UDP: {error}")
        });
        assert_eq!(source_hub.forwarding_children(), 3);
    }
    let parent = viewers
        .iter()
        .position(|(hub, _, _, _, _)| hub.forwarding_children() > 0)
        .unwrap();
    let (hub, _handle, task, _counts, stops) = viewers.remove(parent);
    for stop in stops {
        stop.send_replace(true);
    }
    drop(hub);
    task.abort();
    let before: Vec<_> = viewers
        .iter()
        .map(|(_, _, _, counts, _)| received(counts))
        .collect();
    timeout(Duration::from_secs(60), async {
        loop {
            if viewers
                .iter()
                .zip(&before)
                .all(|((_, _, _, counts, _), before)| advanced(counts, *before))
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
            viewers.iter().map(|(_, _, _, counts, _)| received(counts)).collect::<Vec<_>>()
        )
    });
    publisher.abort();
    source_task.abort();
    relay.abort();
    for (_, _, task, _, stops) in viewers {
        for stop in stops {
            stop.send_replace(true);
        }
        task.abort();
    }
}
