use super::*;
use crate::MemoryNetwork;

async fn read_value<S: DetachedReader>(inner: &mut S, path: &Path) -> Result<Option<Value>, Error> {
    Ok(match inner.read_detached(path).await? {
        Some(record) => Some(record.into_value(&NoCodec)?),
        None => None,
    })
}

async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
    s.write_detached(&Path::parse(p).unwrap(), Record::parsed(v))
        .await
}

async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
    read_value(s, &Path::parse(p).unwrap()).await.unwrap()
}

fn at(p: &str) -> Path {
    Path::parse(p).unwrap()
}

fn to(target: &str) -> Value {
    map([("to", Value::from(target))])
}

/// A rule as the guest's `policy` lists it.
fn rule(text: &str, admits: &[&str]) -> Value {
    map([
        ("rule", Value::from(text)),
        (
            "admits",
            Value::Array(admits.iter().map(|c| Value::from(*c)).collect()),
        ),
    ])
}

#[test]
fn patterns_parse_and_match() {
    let cases = [
        ("*:*", "a:1", true),
        ("*:443", "a:443", true),
        ("*:443", "a:80", false),
        ("a:*", "a:9", true),
        ("a:*", "b:9", false),
        ("a:*", "A.:9", true),
        ("[::1]:80", "[::1]:80", true),
        ("[::1]:80", "[0:0:0:0:0:0:0:1]:80", true),
    ];
    for (pattern, to, expected) in cases {
        let pattern = Pattern::parse(pattern).unwrap();
        assert_eq!(
            pattern.matches(&Endpoint::parse(to).unwrap()),
            expected,
            "{to}"
        );
    }
    for bad in ["*", "a:b", "a b:1", ":1", "a:70000"] {
        assert!(Pattern::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn builders_validate() {
    let policy = Policy::new(());
    assert!(policy.clone().link("a b", "x").is_err());
    assert!(policy.clone().publish(0, "127.0.0.1:1").is_err());
    assert!(policy.clone().publish(1, "127.0.0.1:0").is_err());
    assert!(policy.clone().publish_udp(1, "nope").is_err());
    assert!(policy.clone().guest_addr("").is_err());
    assert!(policy.allow("x").is_err());
}

#[test]
fn addresses_rewrite_to_the_guest_view() {
    let rules = Rules {
        publish_tcp: BTreeMap::from([(80, Endpoint::parse("127.0.0.1:8080").unwrap())]),
        publish_udp: BTreeMap::from([(53, Endpoint::parse("0.0.0.0:5353").unwrap())]),
        guest_addr: Some("10.0.2.15".into()),
        ..Rules::default()
    };
    assert_eq!(
        rules.local(&rules.publish_tcp, "127.0.0.1:8080"),
        "10.0.2.15:80"
    );
    assert_eq!(
        rules.local(&rules.publish_udp, "192.168.1.4:5353"),
        "10.0.2.15:53"
    );
    assert_eq!(
        rules.local(&rules.publish_tcp, "192.168.1.4:40000"),
        "10.0.2.15:40000"
    );
    assert_eq!(rules.local(&rules.publish_tcp, "garbage"), "garbage");
    let plain = Rules::default();
    assert_eq!(plain.local(&plain.publish_tcp, "1.2.3.4:5"), "1.2.3.4:5");
    assert_eq!(
        Rules {
            publish_tcp: rules.publish_tcp.clone(),
            ..Rules::default()
        }
        .local(&rules.publish_tcp, "127.0.0.1:8080"),
        "0.0.0.0:80"
    );
    // Remote and source names are rewritten only where the policy was
    // told them (the connection, the socket).
    let node = map([("remote", Value::from("10.0.0.5:5432"))]);
    assert_eq!(
        rules.rewrite(Kind::Conn, None, Some("db"), None, node.clone()),
        map([("remote", Value::from("db:5432"))])
    );
    assert_eq!(
        rules.rewrite(Kind::Conn, None, None, None, node.clone()),
        node
    );
    let names = VecDeque::from([("10.0.0.7".to_string(), "cache".to_string())]);
    for (from, expected) in [("10.0.0.7:1", "cache:1"), ("10.0.0.8:1", "10.0.0.8:1")] {
        assert_eq!(
            rules.rewrite(
                Kind::Socket,
                None,
                None,
                Some(&names),
                map([("from", Value::from(from))])
            ),
            map([("from", Value::from(expected))])
        );
    }
    assert_eq!(
        rules.rewrite(Kind::Conn, None, None, None, Value::from(1i64)),
        Value::from(1i64)
    );
}

#[tokio::test]
async fn publication_links_and_refusals() {
    let memory = MemoryNetwork::new().with_name("dbhost", ["127.0.0.1"]);
    let mut guest = Policy::new(memory.clone())
        .publish(80, "127.0.0.1:8080")
        .unwrap()
        .publish_udp(53, "127.0.0.1:5353")
        .unwrap()
        .link("db", "127.0.0.1")
        .unwrap()
        .guest_addr("10.0.2.15")
        .unwrap();
    let mut host = memory;

    // Publication: the guest listens on 80, the inner network on 8080.
    let listener = write(
        &mut guest,
        "tcp/listen",
        map([("port", Value::from(80i64))]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{listener}/local")).await,
        Some(Value::from("10.0.2.15:80"))
    );
    assert_eq!(
        read(&mut host, &format!("{listener}/local")).await,
        Some(Value::from("127.0.0.1:8080"))
    );
    let from_host = write(&mut host, "tcp/connect", to("127.0.0.1:8080"))
        .await
        .unwrap();
    read(&mut guest, &format!("{listener}/ready"))
        .await
        .unwrap();
    let accepted = read(&mut guest, &format!("{listener}/accept"))
        .await
        .unwrap();
    let conn = Kind::Conn.path(Kind::Conn.id_of_link(&accepted).unwrap());
    assert_eq!(
        read(&mut guest, &format!("{conn}/local")).await,
        Some(Value::from("10.0.2.15:80"))
    );
    let ready = read(&mut guest, &format!("{conn}/ready/write"))
        .await
        .unwrap();
    assert_eq!(ready.get(&at("local")), Some(&Value::from("10.0.2.15:80")));
    // An inbound connection shows the real client.
    assert_eq!(
        read(&mut guest, &format!("{conn}/remote")).await,
        Some(Value::from("127.0.0.1:49152"))
    );
    assert!(read(&mut host, &format!("{from_host}")).await.is_some());

    // Unpublished listens are refused; so are unlisted destinations.
    for (path, value) in [
        ("tcp/listen", map([("port", Value::from(81i64))])),
        ("tcp/connect", to("example.com:80")),
    ] {
        assert!(
            matches!(
                write(&mut guest, path, value).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{path}"
        );
    }

    // Links: allowed, resolved through the target, named on the way back.
    let db = write(&mut guest, "tcp/connect", to("db:8080"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{db}/remote")).await,
        Some(Value::from("db:8080"))
    );
    assert_eq!(
        read(&mut guest, "resolve/db/addrs/0").await,
        Some(Value::from("127.0.0.1"))
    );
    let Some(Value::Map(names)) = read(&mut guest, "resolve").await else {
        panic!("resolve is a map")
    };
    // No allow rule covers `dbhost`: neither listed nor looked up.
    assert!(names.contains_key("db") && !names.contains_key("dbhost"));
    for name in ["dbhost", "nowhere"] {
        assert!(matches!(
            read_value(&mut guest, &at(&format!("resolve/{name}"))).await,
            Err(Error::PermissionDenied { .. })
        ));
    }
    // A link's readiness answers at once, with the link's node.
    assert_eq!(
        read(&mut guest, "resolve/db/ready").await,
        read(&mut guest, "resolve/db").await
    );
    // Link names compare as a resolver compares them: `DB.` is `db` (no
    // allow rule admits it otherwise).
    let shouted = write(&mut guest, "tcp/connect", to("DB.:8080"))
        .await
        .unwrap();
    read(&mut guest, &format!("{shouted}/ready/write"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{shouted}/state")).await,
        Some(Value::from("open"))
    );
    assert_eq!(
        read(&mut guest, "resolve/DB/addrs/0").await,
        Some(Value::from("127.0.0.1"))
    );

    // UDP: published binds, port-0 client binds, and checked sends.
    let server = write(&mut guest, "udp/bind", map([("port", Value::from(53i64))]))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{server}/local")).await,
        Some(Value::from("10.0.2.15:53"))
    );
    let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    let send = format!("{client}/send");
    let refused = write(
        &mut guest,
        &send,
        map([
            ("to", Value::from("example.com:53")),
            ("bytes", Value::from("q")),
        ]),
    )
    .await;
    assert!(matches!(refused, Err(Error::PermissionDenied { .. })));
    write(
        &mut guest,
        &send,
        map([("to", Value::from("db:5353")), ("bytes", Value::from("q"))]),
    )
    .await
    .unwrap();
    let datagram = read(&mut guest, &format!("{server}/recv")).await.unwrap();
    assert_eq!(
        datagram.get(&at("bytes")),
        Some(&Value::Bytes(b"q".to_vec()))
    );
    assert!(read(&mut guest, &format!("{server}/ready/write"))
        .await
        .is_some());
    // The unpublished client socket answers only where it sent: the
    // server's reply arrives, a stranger's datagram is dropped.
    let from = datagram.get(&at("from")).cloned().unwrap();
    let mut stranger = host.clone();
    let other = write(
        &mut stranger,
        "udp/bind",
        map([("port", Value::from(0i64))]),
    )
    .await
    .unwrap();
    let client_local = read(&mut host, &format!("{client}/local")).await.unwrap();
    let Value::String(client_local) = client_local else {
        panic!("an address")
    };
    let to_client = Endpoint::parse(&client_local).unwrap();
    let to_client = Endpoint::new("127.0.0.1", to_client.port).to_string();
    write(
        &mut stranger,
        &format!("{other}/send"),
        map([
            ("to", Value::from(to_client.as_str())),
            ("bytes", Value::from("x")),
        ]),
    )
    .await
    .unwrap();
    write(
        &mut guest,
        &format!("{server}/send"),
        map([("to", from), ("bytes", Value::from("a"))]),
    )
    .await
    .unwrap();
    let reply = read(&mut guest, &format!("{client}/recv")).await.unwrap();
    assert_eq!(reply.get(&at("bytes")), Some(&Value::Bytes(b"a".to_vec())));
    // It was sent to `db`, and reads back from it.
    assert_eq!(reply.get(&at("from")), Some(&Value::from("db:5353")));
    assert_eq!(read(&mut guest, &format!("{client}/recv")).await, None);
    // An unpublished fixed port binds an ephemeral inner port; the guest
    // sees its own; closing forgets it.
    let fixed = write(&mut guest, "udp/bind", map([("port", Value::from(54i64))]))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{fixed}/local")).await,
        Some(Value::from("10.0.2.15:54"))
    );
    assert_ne!(
        read(&mut host, &format!("{fixed}/local")).await,
        Some(Value::from("0.0.0.0:54"))
    );
    write(&mut guest, &fixed.to_string(), Value::Null)
        .await
        .unwrap();
    // Only the client's ephemeral binding remains.
    assert_eq!(lock(&guest.state).sockets.len(), 1);

    // Everything else passes through.
    assert!(read(&mut guest, "tcp/conns").await.is_some());
    assert!(read(&mut guest.inner().clone(), "tcp").await.is_some());
}

#[test]
fn wildcards_never_admit_local_hosts_and_publications_are_unique() {
    let rules = Rules {
        allow: vec![
            Pattern::parse("*:*").unwrap(),
            Pattern::parse("[::1]:80").unwrap(),
        ],
        ..Rules::default()
    };
    for local in [
        "localhost:5432",
        "localhost.:5432",
        "LocalHost:5432",
        "127.0.0.1:5432",
        "127.0.0.1.:5432",
        "127.0.0.2:5432",
        "127.1:5432",
        "2130706433:5432",
        "0x7f000001:5432",
        "0x7f.0.0.1:5432",
        "0177.0.0.1:5432",
        "0:5432",
        "0.0.0.0:5432",
        "[::]:5432",
        "[::ffff:127.0.0.1]:5432",
        "[::127.0.0.1]:5432",
        "a.localhost:1",
    ] {
        let to = Endpoint::parse(local).unwrap();
        assert!(rules.outbound(&to).is_err(), "{local}");
        assert!(!rules.may_resolve(&to.host), "{local}");
    }
    // Only a rule naming a local host admits it.
    assert!(rules
        .outbound(&Endpoint::parse("[::1]:80").unwrap())
        .is_ok());
    assert!(rules
        .outbound(&Endpoint::parse("1.0.0.1:1").unwrap())
        .is_ok());
    // A wildcard admits only globally routable addresses.
    assert!(rules
        .outbound(&Endpoint::parse("10.0.0.1:1").unwrap())
        .is_err());
    assert!(rules.may_resolve("example.com"));
    assert!(Policy::new(())
        .publish(80, "127.0.0.1:8080")
        .unwrap()
        .publish(80, "127.0.0.1:8081")
        .is_err());
    assert!(Policy::new(())
        .publish_udp(53, "127.0.0.1:53")
        .unwrap()
        .publish_udp(53, "127.0.0.1:54")
        .is_err());
    assert!(same_endpoint(
        &Endpoint::parse("[::1]:1").unwrap(),
        &Endpoint::parse("[0:0:0:0:0:0:0:1]:1").unwrap()
    ));
}

/// A name the guest may reach but that resolves to a local address is
/// refused (no wildcard admits loopback, whatever DNS says); a rule naming
/// a local host admits it; the inner provider is handed the address
/// checked; and the remote reads with the name the guest used.
#[tokio::test]
async fn names_resolving_to_loopback_are_checked_by_address() {
    let memory = MemoryNetwork::new()
        .with_interface("eth0", ["1.2.3.4"])
        .with_name("rebound.example", ["127.0.0.1"])
        .with_name("mixed.example", ["127.0.0.1", "1.2.3.4"])
        .with_name("public.example", ["1.2.3.4"]);
    let mut server = memory.clone();
    write(
        &mut server,
        "tcp/listen",
        map([("port", Value::from(5432i64))]),
    )
    .await
    .unwrap();
    let mut guest = Policy::new(memory.clone()).allow("*:5432").unwrap();
    for spelled in [
        "rebound.example:5432",
        "localhost.:5432",
        "127.1:5432",
        "2130706433:5432",
    ] {
        assert!(
            matches!(
                write(&mut guest, "tcp/connect", to(spelled)).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{spelled}"
        );
    }
    // A name with a local and a public address reaches the public one.
    let mixed = write(&mut guest, "tcp/connect", to("mixed.example:5432"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{mixed}/remote")).await,
        Some(Value::from("mixed.example:5432")),
        "the remote reads as the name the guest used"
    );
    let inner_conn = format!("tcp/conns/{}", PathComponent::id_of(&mixed[2]).unwrap() / 2);
    assert_eq!(
        read(&mut server, &format!("{inner_conn}/remote")).await,
        Some(Value::from("1.2.3.4:5432")),
        "the inner provider was handed the address checked"
    );
    let public = write(&mut guest, "tcp/connect", to("public.example:5432"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{public}/state")).await,
        Some(Value::from("open"))
    );
    // Datagrams likewise: a send to a name resolving to loopback is refused.
    let mut datagrams = Policy::new(memory.clone())
        .allow_unpublished(true)
        .allow("*:53")
        .unwrap();
    let socket = write(
        &mut datagrams,
        "udp/bind",
        map([("port", Value::from(0i64))]),
    )
    .await
    .unwrap();
    assert!(matches!(
        write(
            &mut datagrams,
            &format!("{socket}/send"),
            map([
                ("to", Value::from("rebound.example:53")),
                ("bytes", Value::from("q"))
            ])
        )
        .await,
        Err(Error::PermissionDenied { .. })
    ));

    // A rule naming a local host admits the name, or the address.
    let mut explicit = Policy::new(memory.clone())
        .allow("*:5432")
        .unwrap()
        .allow("127.0.0.1:5432")
        .unwrap();
    let conn = write(&mut explicit, "tcp/connect", to("rebound.example:5432"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut explicit, &format!("{conn}/state")).await,
        Some(Value::from("open"))
    );
    let mut by_name = Policy::new(memory).allow("localhost:5432").unwrap();
    let conn = write(&mut by_name, "tcp/connect", to("localhost:5432"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut by_name, &format!("{conn}/remote")).await,
        Some(Value::from("localhost:5432"))
    );
}

/// An outbound connection's `local` is entirely the guest's when a port
/// source is configured: its port comes from it (here the switch
/// endpoint's own counter, where it stays reserved), never the host's.
/// Without one, ports are not rewritten.
#[tokio::test]
async fn outbound_connections_show_a_guest_side_local_port() {
    use crate::Switch;
    let far = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = far.clone();
    write(
        &mut server,
        "tcp/listen",
        map([
            ("port", Value::from(443i64)),
            ("addr", Value::from("1.2.3.4")),
        ]),
    )
    .await
    .unwrap();
    let switch = Switch::new();
    let mut endpoint = switch.endpoint("web").unwrap();
    // The endpoint's counter moves past its listeners' ports.
    for _ in 0..3 {
        write(
            &mut endpoint,
            "tcp/listen",
            map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
    }
    let mut guest = Policy::new(far)
        .allow("1.2.3.4:443")
        .unwrap()
        .guest_addr("web")
        .unwrap()
        .ephemeral_ports(endpoint.ephemeral_ports());
    let conn = write(&mut guest, "tcp/connect", to("1.2.3.4:443"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{conn}/local")).await,
        Some(Value::from("web:49155"))
    );
    let node = read(&mut guest, &format!("{conn}/ready/write"))
        .await
        .unwrap();
    assert_eq!(node.get(&at("local")), Some(&Value::from("web:49155")));
    // The port is reserved on the switch: the endpoint cannot take it.
    assert!(matches!(
        write(
            &mut endpoint,
            "tcp/listen",
            map([("port", Value::from(49155i64))])
        )
        .await,
        Err(Error::Conflict { .. })
    ));
    let next = write(
        &mut endpoint,
        "tcp/listen",
        map([("port", Value::from(0i64))]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&mut endpoint, &format!("{next}/local")).await,
        Some(Value::from("0.0.0.0:49156"))
    );
    // The host side has its own port, which the guest never sees.
    assert_eq!(
        read(&mut server, "tcp/conns/0/local").await,
        Some(Value::from("1.2.3.4:49152"))
    );
    write(&mut guest, &conn.to_string(), Value::Null)
        .await
        .unwrap();
    assert!(
        lock(&guest.state).outbound.is_empty(),
        "a close forgets the port"
    );
    // ...and frees its reservation.
    write(
        &mut endpoint,
        "tcp/listen",
        map([("port", Value::from(49155i64))]),
    )
    .await
    .unwrap();

    // Without a port source, the host's port shows.
    let mut plain = Policy::new(server.clone()).allow("1.2.3.4:443").unwrap();
    let conn = write(&mut plain, "tcp/connect", to("1.2.3.4:443"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut plain, &format!("{conn}/local")).await,
        Some(Value::from("1.2.3.4:49153"))
    );
    // A source with no ports left leaves the host's.
    let orphan = {
        let switch = Switch::new();
        let endpoint = switch.endpoint("x").unwrap();
        let ports = endpoint.ephemeral_ports();
        drop(endpoint);
        ports
    };
    assert!(orphan.next().is_none());
    let mut orphaned = Policy::new(server)
        .allow("1.2.3.4:443")
        .unwrap()
        .ephemeral_ports(orphan);
    let conn = write(&mut orphaned, "tcp/connect", to("1.2.3.4:443"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut orphaned, &format!("{conn}/local")).await,
        Some(Value::from("1.2.3.4:49154"))
    );
    let lease = EphemeralPorts::default().next().unwrap();
    assert_eq!(lease.port(), 49152);
    assert!(format!("{lease:?} {:?}", EphemeralPorts::default()).contains("49152"));
}

/// A link to a name behaves like a link to a literal for datagrams:
/// the policy sends to the address the inner provider resolves it to,
/// and the replies read back as the link.
#[tokio::test]
async fn datagrams_to_a_link_to_a_name_reach_its_address() {
    let memory = MemoryNetwork::new()
        .with_interface("eth0", ["1.2.3.4"])
        .with_name("db.internal", ["1.2.3.4"]);
    let mut host = memory.clone();
    let server = write(&mut host, "udp/bind", map([("port", Value::from(53i64))]))
        .await
        .unwrap();
    let mut guest = Policy::new(memory).link("db", "db.internal").unwrap();
    let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, "resolve/db/ready").await,
        Some(resolved(&["1.2.3.4".to_string()]))
    );
    assert!(read(&mut guest, "resolve")
        .await
        .unwrap()
        .get(&at("db"))
        .is_some());
    write(
        &mut guest,
        &format!("{client}/send"),
        map([("to", Value::from("db:53")), ("bytes", Value::from("q"))]),
    )
    .await
    .unwrap();
    let request = read(&mut host, &format!("{server}/recv")).await.unwrap();
    let from = request.get(&at("from")).cloned().unwrap();
    write(
        &mut host,
        &format!("{server}/send"),
        map([("to", from), ("bytes", Value::from("a"))]),
    )
    .await
    .unwrap();
    let reply = read(&mut guest, &format!("{client}/recv")).await.unwrap();
    assert_eq!(
        reply.get(&at("from")),
        Some(&Value::from("db:53")),
        "the reply reads as the link"
    );
    // A link whose name the inner provider does not know drops the
    // datagram, as for any unresolvable destination.
    let mut nowhere = Policy::new(MemoryNetwork::new())
        .link("x", "x.invalid")
        .unwrap();
    let socket = write(&mut nowhere, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    write(
        &mut nowhere,
        &format!("{socket}/send"),
        map([("to", Value::from("x:1")), ("bytes", Value::from("q"))]),
    )
    .await
    .unwrap();
    assert_eq!(read(&mut nowhere, "resolve/x").await, None);
    assert_eq!(
        read(&mut nowhere, "resolve/x/ready").await,
        Some(resolved(&[]))
    );
    let Some(Value::Map(names)) = read(&mut nowhere, "resolve").await else {
        panic!("resolve is a map")
    };
    assert!(!names.contains_key("x"), "an unresolved link is not listed");
    // A connect to it is a handle that failed: unreachable.
    let conn = write(&mut nowhere, "tcp/connect", to("x:1")).await.unwrap();
    assert_eq!(
        read(&mut nowhere, &format!("{conn}/reason")).await,
        Some(Value::from("unreachable"))
    );
}

/// A datagram a non-parking read admitted into an ephemeral socket's
/// queue wakes a parked `ready/read` and `udp/ready/wait`: the inner
/// socket, drained, has nothing left to wake them with.
#[tokio::test]
async fn a_datagram_queued_by_a_read_wakes_parked_waits() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    let served = write(&mut server, "udp/bind", map([("port", Value::from(53i64))]))
        .await
        .unwrap();
    let mut guest = Policy::new(memory).allow("1.2.3.4:53").unwrap();
    let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    write(
        &mut guest,
        &format!("{client}/send"),
        map([
            ("to", Value::from("1.2.3.4:53")),
            ("bytes", Value::from("q")),
        ]),
    )
    .await
    .unwrap();
    let request = read(&mut server, &format!("{served}/recv")).await.unwrap();
    let from = request.get(&at("from")).cloned().unwrap();
    let parked = [format!("{client}/ready/read"), "udp/ready/wait".to_string()]
        .map(|p| tokio::spawn(guest.clone().read_detached(&at(&p))));
    tokio::task::yield_now().await;
    assert!(parked.iter().all(|p| !p.is_finished()));
    // The reply arrives, and a non-parking read takes it into the queue
    // before the parked waits re-check the (now empty) inner socket.
    write(
        &mut server,
        &format!("{served}/send"),
        map([("to", from), ("bytes", Value::from("a"))]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{client}/pending")).await,
        Some(Value::Integer(1))
    );
    for parked in parked {
        tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the queued datagram woke the wait")
            .unwrap()
            .unwrap();
    }
}

/// The policy's queue follows its limits, by count and by bytes; a read
/// takes at most a queue's worth from the inner socket.
#[tokio::test]
async fn filtered_queues_follow_the_limits() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    let served = write(&mut server, "udp/bind", map([("port", Value::from(53i64))]))
        .await
        .unwrap();
    let mut guest = Policy::new(memory).allow("1.2.3.4:53").unwrap().limits(
        Limits::default()
            .with_datagram_queue(2)
            .with_datagram_bytes(3),
    );
    let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    write(
        &mut guest,
        &format!("{client}/send"),
        map([
            ("to", Value::from("1.2.3.4:53")),
            ("bytes", Value::from("q")),
        ]),
    )
    .await
    .unwrap();
    let from = read(&mut server, &format!("{served}/recv"))
        .await
        .unwrap()
        .get(&at("from"))
        .cloned()
        .unwrap();
    for bytes in ["ab", "cd", "e", "f"] {
        write(
            &mut server,
            &format!("{served}/send"),
            map([("to", from.clone()), ("bytes", Value::from(bytes))]),
        )
        .await
        .unwrap();
    }
    // Two taken per read; "cd" overflows the bytes (2 + 2 > 3) and drops.
    assert_eq!(
        read(&mut guest, &format!("{client}/pending")).await,
        Some(Value::Integer(1))
    );
    assert_eq!(
        read(&mut guest, &format!("{client}/pending")).await,
        Some(Value::Integer(2))
    );
    for expected in ["ab", "e"] {
        let datagram = read(&mut guest, &format!("{client}/recv")).await.unwrap();
        assert_eq!(
            datagram.get(&at("bytes")),
            Some(&Value::Bytes(expected.as_bytes().to_vec()))
        );
    }
    assert_eq!(read(&mut guest, &format!("{client}/recv")).await, None);
}

/// A connect to a name whose lookup takes time returns at once — a
/// connecting handle the policy holds — and connects to the checked
/// address when the lookup is done, whether the guest parks on the
/// handle, on the lens, or polls.
#[cfg(feature = "edge")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connect_to_a_name_being_looked_up_stays_non_blocking() {
    use crate::{Edge, EdgeConfig};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let edge = Edge::with_config(
        tokio::runtime::Handle::current(),
        EdgeConfig::default().without_names(),
    );
    // Through the host resolver: `localhost` needs a lookup.
    let mut guest = Policy::new(edge)
        .allow(&format!("localhost:{port}"))
        .unwrap();
    let conn = write(&mut guest, "tcp/connect", to(&format!("localhost:{port}")))
        .await
        .unwrap();
    let guest_id = PathComponent::id_of(&conn[2]).unwrap();
    assert_eq!(guest_id % 2, 1, "a slot the policy holds");
    let state = read(&mut guest, &format!("{conn}/state")).await.unwrap();
    assert!(
        state == Value::from("connecting") || state == Value::from("open"),
        "{state:?}"
    );
    write(&mut guest, &format!("{conn}/interest"), Value::from("both"))
        .await
        .unwrap();
    write(
        &mut guest,
        &format!("{conn}/options/nodelay"),
        Value::Bool(true),
    )
    .await
    .unwrap();
    let ready = read(&mut guest, &format!("{conn}/ready/write"))
        .await
        .unwrap();
    assert_eq!(
        ready.get(&at("state")),
        Some(&Value::from("open")),
        "{ready:?}"
    );
    assert_eq!(
        read(&mut guest, &format!("{conn}/remote")).await,
        Some(Value::from(format!("localhost:{port}")))
    );
    assert_eq!(
        read(&mut guest, &format!("{conn}/interest")).await,
        Some(Value::from("both")),
        "the interest set while resolving applies"
    );
    let Some(Value::Map(conns)) = read(&mut guest, "tcp/conns").await else {
        panic!("a listing")
    };
    assert!(conns.contains_key(&guest_id.to_string()));
    let lens = read(&mut guest, "tcp/ready/wait").await.unwrap();
    assert!(
        lens.get(&at(&format!("conns/{guest_id}"))).is_some(),
        "{lens:?}"
    );
    write(&mut guest, &format!("{conn}/tx"), Value::from("x"))
        .await
        .unwrap();
    write(&mut guest, &conn.to_string(), Value::Null)
        .await
        .unwrap();
    assert!(read(&mut guest, &conn.to_string()).await.is_none());
    assert!(lock(&guest.state).slots.is_empty());
}

/// Handles the policy holds while a lookup runs, or after it failed:
/// their reads and writes, and their place in the lens and listing.
#[tokio::test]
async fn held_connections_read_and_write_like_any() {
    let policy = Policy::new(MemoryNetwork::new()).allow("*:1").unwrap();
    let view = policy.view();
    let p = view.resolving(
        ConnectRequest::from_value(&to("pending.example:1")).unwrap(),
        policy
            .rules
            .route(&Endpoint::parse("pending.example:1").unwrap())
            .unwrap(),
    );
    let mut guest = policy.clone();
    // Marked as connecting already, so nothing moves it on meanwhile.
    let pending = view.hold(Slot::Resolving(Resolving {
        starting: true,
        ..p.clone()
    }));
    let failed = view.hold(Slot::Failed(failed_node(&p, "denied")));
    // Resolving: connecting, nothing to read, no room yet.
    assert_eq!(
        read(&mut guest, &format!("{pending}/state")).await,
        Some(Value::from("connecting"))
    );
    assert_eq!(read(&mut guest, &format!("{pending}/rx/4")).await, None);
    assert!(read_value(&mut guest, &at(&format!("{pending}/rx/0")))
        .await
        .is_err());
    assert!(read(&mut guest, &format!("{pending}/tx")).await.is_some());
    assert!(read(&mut guest, &format!("{pending}/shutdown"))
        .await
        .is_some());
    // Only the declared readiness paths park or answer, as on the Engine:
    // anything else beneath `ready` is refused at once.
    for handle in [&pending, &failed] {
        for path in ["ready", "ready/bogus", "ready/read/x"] {
            let at = format!("{handle}/{path}");
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                read_value(&mut guest, &Path::parse(&at).unwrap()),
            )
            .await;
            assert!(
                matches!(
                    got.expect("does not park"),
                    Err(Error::InvalidArgument { .. })
                ),
                "{at}"
            );
        }
    }
    for (path, value, expect) in [
        ("tx", Value::from("x"), "overloaded"),
        ("shutdown", Value::Null, "conflict"),
        ("", Value::from(1i64), "conflict"),
        ("interest", Value::from("bogus"), "invalid"),
        ("options/ttl", Value::from(1i64), "invalid"),
        ("rx/4", Value::Null, "denied"),
        ("nope", Value::Null, "invalid"),
        ("state", Value::Null, "denied"),
    ] {
        let at = if path.is_empty() {
            pending.to_string()
        } else {
            format!("{pending}/{path}")
        };
        let got = match write(&mut guest, &at, value).await {
            Err(Error::Overloaded { .. }) => "overloaded",
            Err(Error::Conflict { .. }) => "conflict",
            Err(Error::InvalidArgument { .. }) => "invalid",
            Err(Error::PermissionDenied { .. }) => "denied",
            Err(Error::NotFound { .. }) => "missing",
            other => panic!("{at}: {other:?}"),
        };
        assert_eq!(got, expect, "{at}");
    }
    // Failed: listed (until its interest is none), answers ready at once.
    assert_eq!(
        read(&mut guest, &format!("{failed}/ready/read")).await,
        Some(failed_node(&p, "denied"))
    );
    assert!(read_value(&mut guest, &at(&format!("{failed}/rx/4")))
        .await
        .is_err());
    assert!(read(&mut guest, &format!("{failed}/tx")).await.is_some());
    assert!(read(&mut guest, &format!("{failed}/shutdown"))
        .await
        .is_some());
    assert!(matches!(
        write(&mut guest, &format!("{failed}/tx"), Value::from("x")).await,
        Err(Error::Conflict { .. })
    ));
    let failed_id = &failed[2];
    assert!(read(&mut guest, &format!("tcp/ready/conns/{failed_id}"))
        .await
        .is_some());
    write(
        &mut guest,
        &format!("{failed}/interest"),
        Value::from("none"),
    )
    .await
    .unwrap();
    assert!(read(&mut guest, &format!("tcp/ready/conns/{failed_id}"))
        .await
        .is_none());
    let Some(Value::Map(conns)) = read(&mut guest, "tcp/conns").await else {
        panic!("a listing")
    };
    assert_eq!(conns.len(), 2);
    // Closing either forgets it; an unknown odd id names nothing.
    for held in [&pending, &failed] {
        write(&mut guest, &held.to_string(), Value::Null)
            .await
            .unwrap();
        assert!(read(&mut guest, &held.to_string()).await.is_none());
    }
    write(&mut guest, "tcp/conns/99", Value::Null)
        .await
        .unwrap();
    assert!(matches!(
        write(&mut guest, "tcp/conns/99/tx", Value::from("x")).await,
        Err(Error::NotFound { .. })
    ));
}

/// A memory network whose lookups of `*.slow` names take until released:
/// absent, `ready` parking, then the addresses scripted for them.
#[derive(Clone)]
struct SlowNames {
    inner: MemoryNetwork,
    released: Arc<(std::sync::atomic::AtomicBool, Gate)>,
    addrs: BTreeMap<String, String>,
    /// When set, `tcp/connect` writes park until it is released too.
    connects: Option<Arc<(std::sync::atomic::AtomicBool, Gate)>>,
    /// Whether it serves the aggregate lenses.
    lens: bool,
}

impl SlowNames {
    fn new(inner: MemoryNetwork, addrs: &[(&str, &str)]) -> Self {
        Self {
            inner,
            released: Arc::default(),
            addrs: addrs
                .iter()
                .map(|(name, addr)| (name.to_string(), addr.to_string()))
                .collect(),
            connects: None,
            lens: true,
        }
    }
}

impl SlowNames {
    fn release(&self) {
        self.released
            .0
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.released.1.notify();
    }
}

impl DetachedReader for SlowNames {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<String> = from.iter().map(str::to_string).collect();
        if !self.lens && parts.len() >= 2 && parts[1] == "ready" {
            return Box::pin(async { Ok(None) });
        }
        let slow = match parts.as_slice() {
            [resolve, name, ..] if resolve == "resolve" => {
                PathComponent::key_of(name).and_then(|name| self.addrs.get(name.as_ref()).cloned())
            }
            _ => None,
        };
        let Some(addr) = slow else {
            return self.inner.read_detached(from);
        };
        let (released, ready) = (self.released.clone(), parts.len() == 3);
        Box::pin(async move {
            let node = || Record::parsed(resolved(std::slice::from_ref(&addr)));
            if ready {
                released
                    .1
                    .wait_until(|| {
                        released
                            .0
                            .load(std::sync::atomic::Ordering::SeqCst)
                            .then_some(())
                    })
                    .await;
                return Ok(Some(node()));
            }
            Ok(released
                .0
                .load(std::sync::atomic::Ordering::SeqCst)
                .then(node))
        })
    }
}

impl crate::Release for SlowNames {
    fn release(&self) {
        self.inner.release();
    }
}

impl DetachedWriter for SlowNames {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (Some(held), true) = (self.connects.clone(), *to == at("tcp/connect")) else {
            return self.inner.write_detached(to, data);
        };
        let (mut inner, to) = (self.inner.clone(), to.clone());
        Box::pin(async move {
            held.1
                .wait_until(|| {
                    held.0
                        .load(std::sync::atomic::Ordering::SeqCst)
                        .then_some(())
                })
                .await;
            inner.write_detached(&to, data).await
        })
    }
}

/// Connections to names whose lookups take time: held, then connected (by
/// the lens's wait, by a read, or by a parked `ready`), or failed when the
/// name resolves to a local address no rule admits.
#[tokio::test]
async fn held_connections_connect_when_their_lookup_is_done() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    write(
        &mut server,
        "tcp/listen",
        map([("port", Value::from(5432i64))]),
    )
    .await
    .unwrap();
    let slow = SlowNames::new(
        memory,
        &[("db.slow", "1.2.3.4"), ("rebound.slow", "127.0.0.1")],
    );
    let mut guest = Policy::new(slow.clone()).allow("*:5432").unwrap();
    let by_wait = write(&mut guest, "tcp/connect", to("db.slow:5432"))
        .await
        .unwrap();
    let by_read = write(&mut guest, "tcp/connect", to("db.slow:5432"))
        .await
        .unwrap();
    let denied_conn = write(&mut guest, "tcp/connect", to("rebound.slow:5432"))
        .await
        .unwrap();
    for conn in [&by_wait, &by_read, &denied_conn] {
        assert_eq!(
            read(&mut guest, &format!("{conn}/state")).await,
            Some(Value::from("connecting")),
            "{conn}"
        );
    }
    let parked = tokio::spawn(guest.clone().read_detached(&at("tcp/ready/wait")));
    let parked_ready = tokio::spawn(
        guest
            .clone()
            .read_detached(&at(&format!("{by_read}/ready/write"))),
    );
    tokio::task::yield_now().await;
    assert!(!parked.is_finished() && !parked_ready.is_finished());
    slow.release();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
        .await
        .expect("the lookup woke the wait")
        .unwrap()
        .unwrap()
        .unwrap()
        .into_value(&NoCodec)
        .unwrap();
    assert!(
        !ready_is_empty(&Lens::Tcp.parse(Some(ready.clone()))),
        "{ready:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), parked_ready)
        .await
        .expect("the lookup woke the ready")
        .unwrap()
        .unwrap();
    for conn in [&by_wait, &by_read] {
        assert_eq!(
            read(&mut guest, &format!("{conn}/state")).await,
            Some(Value::from("open")),
            "{conn}"
        );
        assert_eq!(
            read(&mut guest, &format!("{conn}/remote")).await,
            Some(Value::from("db.slow:5432"))
        );
    }
    assert_eq!(
        read(&mut guest, &format!("{denied_conn}/reason")).await,
        Some(Value::from("denied"))
    );
    let Some(Value::Map(conns)) = read(&mut guest, "tcp/conns").await else {
        panic!("a listing")
    };
    assert_eq!(conns.len(), 3, "{conns:?}");
    for conn in [&by_wait, &by_read, &denied_conn] {
        write(&mut guest, &conn.to_string(), Value::Null)
            .await
            .unwrap();
    }
    assert!(lock(&guest.state).slots.is_empty());
    assert!(lock(&guest.state).live_of.is_empty());
    use crate::Release;
    guest.release();
}

/// The watch re-arm pattern: `tcp/ready/wait` parked first (as a block's
/// one watch is), then a connect to a name not cached yet — through the
/// whole fw stack, `Resume(Union(switch, Policy(..)))`. The held
/// connection's lookup must wake the parked wait when it completes.
#[tokio::test]
async fn a_connect_held_after_the_wait_parked_wakes_it() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    write(
        &mut server,
        "tcp/listen",
        map([("port", Value::from(5432i64))]),
    )
    .await
    .unwrap();
    let slow = SlowNames::new(memory, &[("db.slow", "1.2.3.4")]);
    let switch = crate::Switch::new();
    let policy = Policy::new(slow.clone()).allow("*:5432").unwrap();
    for stack in ["policy", "resume", "union", "fw"] {
        let mut view: Box<dyn DetachedStoreClone> = match stack {
            "policy" => Box::new(policy.clone()),
            "resume" => Box::new(crate::Resume::new(policy.clone())),
            "union" => Box::new(crate::Union::new(
                switch.endpoint("u").unwrap(),
                policy.clone(),
            )),
            _ => Box::new(crate::Resume::new(crate::Union::new(
                switch.endpoint("web").unwrap(),
                policy.clone(),
            ))),
        };
        let direct = stack;
        let parked = tokio::spawn(view.read_detached(&at("tcp/ready/wait")));
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "{direct}: nothing is ready");
        let conn = view
            .write_detached(&at("tcp/connect"), Record::parsed(to("db.slow:5432")))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "{direct}: the lookup runs");
        slow.release();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .unwrap_or_else(|_| {
                panic!("direct={direct}: the held connect's lookup woke the parked wait")
            })
            .unwrap()
            .unwrap()
            .unwrap()
            .into_value(&NoCodec)
            .unwrap();
        assert!(
            ready.get(&at(&format!("conns/{}", &conn[2]))).is_some(),
            "{direct}: {ready:?}"
        );
        view.write_detached(&conn, Record::parsed(Value::Null))
            .await
            .unwrap();
        // The server shares the inner network: leave nothing ready there.
        let accepted = read(&mut server, "tcp/listeners/0/accept").await.unwrap();
        let accepted = Kind::Conn.path(Kind::Conn.id_of_link(&accepted).unwrap());
        write(&mut server, &accepted.to_string(), Value::Null)
            .await
            .unwrap();
        slow.released
            .0
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Over a provider serving no lens, a wait on a held connection parks
/// on its lookup — on a single-threaded executor, other tasks run (it used
/// to retry without parking).
#[tokio::test(flavor = "current_thread")]
async fn a_wait_without_an_inner_lens_parks_on_lookups() {
    let mut slow = SlowNames::new(MemoryNetwork::new(), &[("rebound.slow", "127.0.0.1")]);
    slow.lens = false;
    let mut guest = Policy::new(slow.clone()).allow("*:5432").unwrap();
    assert_eq!(
        read(&mut guest, "tcp/ready/wait").await,
        None,
        "nothing held"
    );
    let conn = write(&mut guest, "tcp/connect", to("rebound.slow:5432"))
        .await
        .unwrap();
    let parked = tokio::spawn(guest.clone().read_detached(&at("tcp/ready/wait")));
    tokio::task::yield_now().await;
    assert!(!parked.is_finished());
    slow.release();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
        .await
        .expect("the lookup woke the wait")
        .unwrap()
        .unwrap()
        .unwrap()
        .into_value(&NoCodec)
        .unwrap();
    assert_eq!(
        ready.get(&at(&format!("conns/{}/state", &conn[2]))),
        Some(&Value::from("failed")),
        "denied: it resolves to loopback"
    );
}

/// A store the test can hold both kinds of view behind.
trait DetachedStoreClone: DetachedReader + DetachedWriter {}
impl<T: DetachedReader + DetachedWriter> DetachedStoreClone for T {}

/// `udp/ready/wait` parked before any ephemeral socket existed still
/// wakes for a datagram a later read queued in the policy.
#[tokio::test]
async fn a_udp_wait_parked_before_any_socket_sees_the_policy_queue() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    let served = write(&mut server, "udp/bind", map([("port", Value::from(53i64))]))
        .await
        .unwrap();
    let mut guest = Policy::new(memory).allow("1.2.3.4:53").unwrap();
    let parked = tokio::spawn(guest.clone().read_detached(&at("udp/ready/wait")));
    tokio::task::yield_now().await;
    let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    write(
        &mut guest,
        &format!("{client}/send"),
        map([
            ("to", Value::from("1.2.3.4:53")),
            ("bytes", Value::from("q")),
        ]),
    )
    .await
    .unwrap();
    let from = read(&mut server, &format!("{served}/recv"))
        .await
        .unwrap()
        .get(&at("from"))
        .cloned()
        .unwrap();
    write(
        &mut server,
        &format!("{served}/send"),
        map([("to", from), ("bytes", Value::from("a"))]),
    )
    .await
    .unwrap();
    // A non-parking read takes the reply into the policy's queue.
    assert_eq!(
        read(&mut guest, &format!("{client}/pending")).await,
        Some(Value::Integer(1))
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), parked)
        .await
        .expect("the queued reply woke the wait")
        .unwrap()
        .unwrap();
}

/// What a policy answers for counts against its limits: connections it
/// opened or holds (`Limits::conns`), lookups it waits on at once
/// (`Limits::lookups`).
#[tokio::test]
async fn held_connections_and_lookups_are_budgeted() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    write(
        &mut server,
        "tcp/listen",
        map([("port", Value::from(5432i64))]),
    )
    .await
    .unwrap();
    let slow = SlowNames::new(memory, &[("db.slow", "1.2.3.4")]);
    let mut guest = Policy::new(slow)
        .allow("*:5432")
        .unwrap()
        .limits(Limits::default().with_conns(3).with_lookups(1));
    let first = write(&mut guest, "tcp/connect", to("db.slow:5432"))
        .await
        .unwrap();
    assert!(
        matches!(
            write(&mut guest, "tcp/connect", to("db.slow:5432")).await,
            Err(Error::ResourceLimit { .. })
        ),
        "one lookup at a time"
    );
    write(&mut guest, "tcp/connect", to("1.2.3.4:5432"))
        .await
        .unwrap();
    write(&mut guest, "tcp/connect", to("1.2.3.4:5432"))
        .await
        .unwrap();
    assert!(
        matches!(
            write(&mut guest, "tcp/connect", to("1.2.3.4:5432")).await,
            Err(Error::ResourceLimit { .. })
        ),
        "three connections at most"
    );
    write(&mut guest, &first.to_string(), Value::Null)
        .await
        .unwrap();
    write(&mut guest, "tcp/connect", to("1.2.3.4:5432"))
        .await
        .unwrap();
}

/// An advance cancelled while it connects leaves no claimed slot: the
/// slot goes back to resolving and a later advance connects it.
#[tokio::test]
async fn a_cancelled_advance_leaves_the_slot_to_advance_again() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut server = memory.clone();
    write(
        &mut server,
        "tcp/listen",
        map([("port", Value::from(5432i64))]),
    )
    .await
    .unwrap();
    let mut slow = SlowNames::new(memory, &[("db.slow", "1.2.3.4")]);
    let connects: Arc<(std::sync::atomic::AtomicBool, Gate)> = Arc::default();
    slow.connects = Some(connects.clone());
    let policy = Policy::new(slow).allow("*:5432").unwrap();
    let view = policy.view();
    let p = view.resolving(
        ConnectRequest::from_value(&to("db.slow:5432")).unwrap(),
        policy
            .rules
            .route(&Endpoint::parse("db.slow:5432").unwrap())
            .unwrap(),
    );
    let held = view.hold(Slot::Resolving(p));
    let k = PathComponent::id_of(&held[2]).unwrap() / 2;
    let addrs = vec!["1.2.3.4".to_string()];
    // The connect parks; the advance is dropped mid-way.
    assert!(poll_once(view.advance(k, Some(addrs.clone()))).is_pending());
    assert!(matches!(
        lock(&policy.state).slots.get(&k),
        Some(Slot::Resolving(p)) if !p.starting
    ));
    connects.0.store(true, std::sync::atomic::Ordering::SeqCst);
    connects.1.notify();
    view.advance(k, Some(addrs)).await;
    assert!(matches!(
        lock(&policy.state).slots.get(&k),
        Some(Slot::Live(_))
    ));
}

/// A published socket replies to any recent source by default (server
/// semantics); one published allowlisted replies only where the rules
/// admit.
#[tokio::test]
async fn allowlisted_publications_reply_only_where_the_rules_admit() {
    let memory = MemoryNetwork::new().with_interface("eth0", ["1.2.3.4"]);
    let mut outside = memory.clone();
    let stranger = write(&mut outside, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    for (strict, port) in [(false, 5353i64), (true, 5354)] {
        let base = Policy::new(memory.clone());
        let mut guest = if strict {
            base.publish_udp_allowlisted(53, &format!("1.2.3.4:{port}"))
        } else {
            base.publish_udp(53, &format!("1.2.3.4:{port}"))
        }
        .unwrap();
        let server = write(&mut guest, "udp/bind", map([("port", Value::from(53i64))]))
            .await
            .unwrap();
        write(
            &mut outside,
            &format!("{stranger}/send"),
            map([
                ("to", Value::from(format!("1.2.3.4:{port}"))),
                ("bytes", Value::from("q")),
            ]),
        )
        .await
        .unwrap();
        let request = read(&mut guest, &format!("{server}/recv")).await.unwrap();
        let from = request.get(&at("from")).cloned().unwrap();
        let reply = write(
            &mut guest,
            &format!("{server}/send"),
            map([("to", from), ("bytes", Value::from("a"))]),
        )
        .await;
        assert_eq!(
            matches!(reply, Err(Error::PermissionDenied { .. })),
            strict,
            "{strict}: {reply:?}"
        );
        write(&mut guest, &server.to_string(), Value::Null)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn unpublished_listens_pass_when_allowed() {
    let mut guest = Policy::new(MemoryNetwork::new())
        .allow_unpublished(true)
        .allow("localhost:81")
        .unwrap();
    let listener = write(
        &mut guest,
        "tcp/listen",
        map([("port", Value::from(81i64))]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{listener}/local")).await,
        Some(Value::from("0.0.0.0:81"))
    );
    write(&mut guest, "udp/bind", map([("port", Value::from(54i64))]))
        .await
        .unwrap();
    let conn = write(&mut guest, "tcp/connect", to("localhost:81"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{conn}/state")).await,
        Some(Value::from("open"))
    );
    // An empty inner resolve listing still lists links.
    assert!(read(&mut guest, "resolve").await.is_some());
}

fn full_config() -> PolicyConfig {
    PolicyConfig::new()
        .link("db", "10.0.0.5")
        .allow("*:443")
        .allow("[::2]:80")
        .connect("api.example:443")
        // Not sorted: reported back as given.
        .expose(8443)
        .expose(80)
        .publish(80, "127.0.0.1:8080")
        .publish_udp(53, "127.0.0.1:5353", Replies::Allowlisted)
        .publish_udp(54, "127.0.0.1:5454", Replies::Any)
        .allow_unpublished(true)
        .guest_addr("web")
        .limits(Limits::default().with_conns(8))
        .reserve("peer")
}

/// A policy is a value: built from a config, it reports the same config,
/// and the builders report what they were told.
#[test]
fn a_policy_round_trips_its_config() {
    let config = full_config();
    let policy = Policy::from_config((), &config).unwrap();
    assert_eq!(policy.config(), config);
    assert_eq!(policy.limits.conns, 8);
    let built = Policy::new(())
        .allow("*:443")
        .unwrap()
        .publish_udp_allowlisted(53, "127.0.0.1:5353")
        .unwrap();
    assert_eq!(
        built.config(),
        PolicyConfig::new()
            .allow("*:443")
            .publish_udp(53, "127.0.0.1:5353", Replies::Allowlisted)
    );
    assert_eq!(Policy::new(()).config(), PolicyConfig::default());
    // Malformed parts fail the build.
    for bad in [
        PolicyConfig::new().allow("nope"),
        PolicyConfig::new().connect("nope"),
        PolicyConfig::new().link("a b", "x"),
        PolicyConfig::new().publish(0, "127.0.0.1:1"),
        PolicyConfig::new()
            .publish(80, "127.0.0.1:1")
            .publish(80, "127.0.0.1:2"),
        PolicyConfig::new().guest_addr(""),
    ] {
        assert!(Policy::from_config((), &bad).is_err(), "{bad:?}");
    }
}

/// A port the guest does not expose cannot be published, whichever is
/// said first.
#[test]
fn only_exposed_ports_publish() {
    let refused = Policy::from_config(
        (),
        &PolicyConfig::new().expose(80).publish(81, "127.0.0.1:1"),
    )
    .err()
    .expect("refused");
    assert!(
        matches!(&refused, Error::InvalidArgument { .. })
            && refused.to_string().contains("exposes only [80]"),
        "{refused}"
    );
    let published_first = Policy::new(()).publish(81, "127.0.0.1:1").unwrap();
    assert!(published_first.clone().expose([80]).is_err());
    published_first.expose([80, 81]).unwrap();
    // Without a declaration, any port publishes.
    Policy::new(()).publish(81, "127.0.0.1:1").unwrap();
}

/// The effective allowlist is what both the host's grant and the guest's
/// declaration admit; a wildcard never meets a local host.
#[test]
fn declared_connects_narrow_the_grant() {
    let effective = |granted: &[&str], declared: Option<&[&str]>| {
        let mut policy = Policy::new(());
        for pattern in granted {
            policy = policy.allow(pattern).unwrap();
        }
        if let Some(declared) = declared {
            policy = policy.declare_connect(declared.iter().copied()).unwrap();
        }
        policy
            .rules
            .allow
            .iter()
            .map(Pattern::text)
            .collect::<Vec<_>>()
    };
    assert_eq!(effective(&["*:443"], None), ["*:443"]);
    assert_eq!(
        effective(&["*:443"], Some(&["api.example:443"])),
        ["api.example:443"]
    );
    assert_eq!(
        effective(&["*:*"], Some(&["api.example:*", "*:53"])),
        ["api.example:*", "*:53"]
    );
    assert_eq!(
        effective(&["*:443"], Some(&["api.example:80"])),
        Vec::<String>::new()
    );
    assert_eq!(
        effective(&["a.example:*"], Some(&["A.example.:9"])),
        ["a.example:9"]
    );
    assert_eq!(
        effective(&["*:*"], Some(&["localhost:80"])),
        Vec::<String>::new()
    );
    assert_eq!(
        effective(&["localhost:*"], Some(&["localhost:80"])),
        ["localhost:80"]
    );
    assert_eq!(
        effective(&["[::1]:*", "[::1]:80"], Some(&["[::1]:80"])),
        ["[::1]:80"]
    );
    assert_eq!(effective(&["*:443"], Some(&[])), Vec::<String>::new());
}

/// A declaration refuses what the grant alone would admit, links stay
/// admitted, and lookups follow the effective rules.
#[tokio::test]
async fn a_declared_connect_refuses_other_hosts() {
    let mut guest = Policy::new(MemoryNetwork::new().with_name("api.example", ["127.0.0.1"]))
        .allow("*:443")
        .unwrap()
        .declare_connect(["api.example:443"])
        .unwrap()
        .link("db", "127.0.0.1")
        .unwrap();
    for refused in ["other.example:443", "10.0.0.1:443", "api.example:80"] {
        assert!(
            matches!(
                write(&mut guest, "tcp/connect", to(refused)).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{refused}"
        );
    }
    assert!(matches!(
        read_value(&mut guest, &resolve_path("other.example", false)).await,
        Err(Error::PermissionDenied { .. })
    ));
    // The link needs no rule.
    write(&mut guest, "tcp/connect", to("db:5432"))
        .await
        .unwrap();
}

/// The guest reads its effective policy in its own terms — never a host
/// address or port — and cannot write it.
#[tokio::test]
async fn the_guest_reads_its_policy() {
    let mut guest = Policy::from_config(MemoryNetwork::new(), &full_config()).unwrap();
    let policy = read(&mut guest, "policy").await.unwrap();
    assert_eq!(
        policy,
        map([
            ("links", map([("db", Value::Bool(true))])),
            (
                "allow",
                Value::Array(vec![rule("api.example:443", &["global"])])
            ),
            (
                "tcp",
                map([
                    ("80", map([("published", Value::Bool(true))])),
                    ("8443", map([("published", Value::Bool(false))])),
                ])
            ),
            (
                "udp",
                map([
                    (
                        "53",
                        map([
                            ("published", Value::Bool(true)),
                            ("replies", Value::from("allowlisted")),
                        ])
                    ),
                    (
                        "54",
                        map([
                            ("published", Value::Bool(true)),
                            ("replies", Value::from("any")),
                        ])
                    ),
                ])
            ),
            ("allow_unpublished", Value::Bool(true)),
        ])
    );
    let text = format!("{policy:?}");
    for host_side in ["8080", "5353", "10.0.0.5", "127.0.0.1"] {
        assert!(!text.contains(host_side), "{host_side} leaked: {text}");
    }
    assert_eq!(
        read(&mut guest, "policy/tcp/80/published").await,
        Some(Value::Bool(true))
    );
    assert_eq!(
        read(&mut guest, "policy/allow/0/rule").await,
        Some(Value::from("api.example:443"))
    );
    for path in ["policy", "policy/allow", "policy/tcp/80"] {
        assert!(
            matches!(
                write(&mut guest, path, Value::Null).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{path}"
        );
    }
    structfs_core_store::conformance::check_read_consistency(
        &mut crate::conformance::BlockingReader::new(guest),
        &at("policy"),
        4,
    );
}

/// Reserved names (another network's) are refused outright — connects,
/// datagrams and lookups — whatever the allowlist says, however spelt.
#[tokio::test]
async fn reserved_names_are_refused_outright() {
    let mut guest = Policy::new(
        MemoryNetwork::new()
            .with_interface("eth0", ["10.0.0.2"])
            .with_name("db", ["10.0.0.2"]),
    )
    .allow("*:*")
    .unwrap()
    .reserve(["db"])
    .unwrap();
    for to in ["db:5432", "DB.:5432"] {
        assert!(
            matches!(
                write(&mut guest, "tcp/connect", self::to(to)).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{to}"
        );
    }
    assert!(matches!(
        read_value(&mut guest, &at("resolve/db")).await,
        Err(Error::PermissionDenied { .. })
    ));
    let socket = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
        .await
        .unwrap();
    assert!(matches!(
        write(
            &mut guest,
            &format!("{socket}/send"),
            map([("to", Value::from("db:53")), ("bytes", Value::from("x"))])
        )
        .await,
        Err(Error::PermissionDenied { .. })
    ));
    assert!(read(&mut guest, "resolve")
        .await
        .is_some_and(|names| names.get(&at("db")).is_none()));
}

/// A policy over a policy reads only its inner provider's links: its own
/// fields are authoritative (enforcement narrows anyway), so nothing of the
/// inner policy's — its patterns or ports — shows through.
#[tokio::test]
async fn a_nested_policy_shows_only_its_own_rules() {
    let inner = Policy::new(MemoryNetwork::new())
        .allow("*:80")
        .unwrap()
        .publish(81, "127.0.0.1:9081")
        .unwrap()
        .link("cache", "10.0.0.9")
        .unwrap();
    let mut outer = Policy::new(inner)
        .allow("*:443")
        .unwrap()
        .publish(80, "127.0.0.1:9080")
        .unwrap();
    assert_eq!(
        read(&mut outer, "policy").await,
        Some(map([
            ("links", map([("cache", Value::Bool(true))])),
            ("allow", Value::Array(vec![rule("*:443", &["global"])])),
            (
                "tcp",
                map([("80", map([("published", Value::Bool(true))]))])
            ),
            ("udp", Value::map()),
            ("allow_unpublished", Value::Bool(false)),
        ]))
    );
}

/// A declared `expose` bounds pass-through listens too: with
/// `allow_unpublished`, only exposed ports (and port 0) listen.
#[tokio::test]
async fn exposed_ports_bound_unpublished_listens() {
    let mut guest = Policy::new(MemoryNetwork::new())
        .allow_unpublished(true)
        .expose([7])
        .unwrap();
    let listen = |port: i64| map([("port", Value::from(port))]);
    write(&mut guest, "tcp/listen", listen(7)).await.unwrap();
    write(&mut guest, "tcp/listen", listen(0)).await.unwrap();
    assert!(matches!(
        write(&mut guest, "tcp/listen", listen(8)).await,
        Err(Error::PermissionDenied { .. })
    ));
    // Without a declaration, every port passes.
    let mut open = Policy::new(MemoryNetwork::new()).allow_unpublished(true);
    write(&mut open, "tcp/listen", listen(8)).await.unwrap();
}

/// Connections the policy held itself and closed count in the observed
/// totals.
#[tokio::test]
async fn closed_held_connections_count_as_closed() {
    let mut guest = Policy::new(MemoryNetwork::new().with_name("gone", Vec::<String>::new()))
        .allow("*:*")
        .unwrap();
    let conn = write(&mut guest, "tcp/connect", to("gone:1"))
        .await
        .unwrap();
    assert_eq!(
        read(&mut guest, &format!("{conn}/state")).await,
        Some(Value::from("failed"))
    );
    write(&mut guest, &conn.to_string(), Value::Null)
        .await
        .unwrap();
    assert_eq!(
        guest.observe().to_value().get(&at("totals/closed")),
        Some(&Value::Unsigned(1))
    );
}

/// The addresses of every class, as a network with a listener on port 80
/// at each, and names resolving to them.
fn classes_network() -> MemoryNetwork {
    MemoryNetwork::new()
        .with_interface(
            "eth0",
            [
                "1.2.3.4",
                "10.0.0.1",
                "192.168.1.1",
                "100.64.0.1",
                "fd00::1",
                "192.0.2.1",
                "169.254.169.254",
                "169.254.1.1",
                "fe80::1",
                "224.0.0.1",
                "255.255.255.255",
                "0.1.2.3",
                "100.100.100.200",
            ],
        )
        .with_name("public.example", ["1.2.3.4"])
        .with_name("db.internal", ["10.0.0.1"])
        .with_name("metadata.example", ["169.254.169.254"])
        .with_name("mixed.example", ["169.254.169.254", "10.0.0.1", "1.2.3.4"])
        .with_name("a.example.com", ["1.2.3.4"])
        .with_name("b.a.example.com", ["1.2.3.4"])
        .with_name("example.com", ["1.2.3.4"])
        .with_name("private.example.com", ["10.0.0.1"])
        .with_name("evil-example.com", ["1.2.3.4"])
}

async fn connects(policy: &mut Policy<MemoryNetwork>, target: &str) -> Result<Value, Error> {
    let conn = write(policy, "tcp/connect", to(target)).await?;
    Ok(read(policy, &format!("{conn}/state")).await.unwrap())
}

/// A wildcard admits only globally routable addresses (and names that
/// resolve to them): never link-local, metadata, multicast, broadcast,
/// reserved, documentation or private ones, in any spelling.
#[tokio::test]
async fn wildcards_admit_only_global_addresses() {
    let net = classes_network();
    let mut raw = net.clone();
    write(&mut raw, "tcp/listen", map([("port", Value::from(80i64))]))
        .await
        .unwrap();
    let mut policy = Policy::new(net).allow("*:80").unwrap();
    for refused in [
        "169.254.169.254:80",
        "2852039166:80",
        "0xa9fea9fe:80",
        "[::ffff:169.254.169.254]:80",
        "[::169.254.169.254]:80",
        "[64:ff9b::a9fe:a9fe]:80",
        "169.254.1.1:80",
        "[fe80::1]:80",
        "[fd00::1]:80",
        "10.0.0.1:80",
        "167772161:80",
        "192.168.1.1:80",
        "100.64.0.1:80",
        "100.100.100.200:80",
        "192.0.2.1:80",
        "224.0.0.1:80",
        "255.255.255.255:80",
        "0.1.2.3:80",
    ] {
        assert!(
            matches!(
                connects(&mut policy, refused).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{refused}"
        );
    }
    assert_eq!(
        connects(&mut policy, "1.2.3.4:80").await.unwrap(),
        Value::from("open")
    );
    assert_eq!(
        connects(&mut policy, "public.example:80").await.unwrap(),
        Value::from("open")
    );
    // A name resolving to a class the wildcard never admits is refused
    // after resolution; one resolving to several reaches the global one.
    for name in ["db.internal:80", "metadata.example:80"] {
        assert!(
            matches!(
                write(&mut policy, "tcp/connect", to(name)).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{name}"
        );
    }
    let mixed = write(&mut policy, "tcp/connect", to("mixed.example:80"))
        .await
        .unwrap();
    let inner_conn = mixed[2].parse::<u64>().unwrap() / 2;
    assert_eq!(
        read(
            &mut policy.inner().clone(),
            &format!("tcp/conns/{inner_conn}/remote")
        )
        .await,
        Some(Value::from("1.2.3.4:80"))
    );
}

/// Private ranges are admitted by explicit rules — a CIDR, an address, a
/// name — and the special classes only by a rule naming that very
/// address.
#[tokio::test]
async fn explicit_rules_admit_by_class() {
    let net = classes_network();
    let mut raw = net.clone();
    write(&mut raw, "tcp/listen", map([("port", Value::from(80i64))]))
        .await
        .unwrap();
    let mut policy = Policy::new(net.clone())
        .allow("10.0.0.0/8:80")
        .unwrap()
        .allow("[fd00::/8]:*")
        .unwrap()
        .allow("169.254.0.0/16:80")
        .unwrap()
        .allow("db.internal:80")
        .unwrap();
    for admitted in [
        "10.0.0.1:80",
        "167772161:80",
        "[::ffff:10.0.0.1]:80",
        "[fd00::1]:80",
    ] {
        assert_eq!(
            connects(&mut policy, admitted).await.unwrap(),
            Value::from("open"),
            "{admitted}"
        );
    }
    assert_eq!(
        connects(&mut policy, "db.internal:80").await.unwrap(),
        Value::from("open")
    );
    // A network never admits link-local or metadata addresses; no rule
    // here names them.
    for refused in [
        "169.254.1.1:80",
        "169.254.169.254:80",
        "1.2.3.4:80",
        "10.0.0.1:81",
    ] {
        assert!(
            matches!(
                connects(&mut policy, refused).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{refused}"
        );
    }
    // A rule naming the address admits it, however the guest spells it.
    let mut metadata = Policy::new(net.clone())
        .allow("169.254.169.254:80")
        .unwrap();
    for spelled in [
        "169.254.169.254:80",
        "2852039166:80",
        "[::ffff:169.254.169.254]:80",
    ] {
        assert_eq!(
            connects(&mut metadata, spelled).await.unwrap(),
            Value::from("open"),
            "{spelled}"
        );
    }
    for literal in [
        "224.0.0.1:80",
        "255.255.255.255:80",
        "0.1.2.3:80",
        "[fe80::1]:80",
    ] {
        let mut one = Policy::new(net.clone()).allow(literal).unwrap();
        assert!(
            write(&mut one, "tcp/connect", to(literal)).await.is_ok(),
            "{literal}"
        );
    }
    // A name alone admits only global addresses: no DNS rebinding into
    // the host's LAN, nor onto metadata. The refusal names the rule to add.
    let mut by_name = Policy::new(net.clone())
        .allow("db.internal:80")
        .unwrap()
        .allow("metadata.example:80")
        .unwrap()
        .allow("public.example:80")
        .unwrap();
    let refused = write(&mut by_name, "tcp/connect", to("db.internal:80")).await;
    match refused {
        Err(Error::PermissionDenied { message }) => {
            assert!(message.contains("'10.0.0.1:80'"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        write(&mut by_name, "tcp/connect", to("metadata.example:80")).await,
        Err(Error::PermissionDenied { .. })
    ));
    assert_eq!(
        connects(&mut by_name, "public.example:80").await.unwrap(),
        Value::from("open")
    );
    // A wildcard reaching a private address by name needs a rule for the
    // address too.
    let mut both = Policy::new(net)
        .allow("*:80")
        .unwrap()
        .allow("10.0.0.0/8:80")
        .unwrap();
    assert_eq!(
        connects(&mut both, "db.internal:80").await.unwrap(),
        Value::from("open")
    );
}

/// `*.example.com` admits names beneath it (never itself, a lookalike,
/// or an address), and what they resolve to must be global.
#[tokio::test]
async fn label_wildcards_admit_subdomains() {
    let net = classes_network();
    let mut raw = net.clone();
    write(&mut raw, "tcp/listen", map([("port", Value::from(443i64))]))
        .await
        .unwrap();
    let mut policy = Policy::new(net).allow("*.example.com:443").unwrap();
    for admitted in [
        "a.example.com:443",
        "b.a.example.com:443",
        "A.Example.COM.:443",
    ] {
        assert_eq!(
            connects(&mut policy, admitted).await.unwrap(),
            Value::from("open"),
            "{admitted}"
        );
    }
    for refused in [
        "example.com:443",
        "evil-example.com:443",
        "1.2.3.4:443",
        "a.example.com:80",
        "private.example.com:443",
    ] {
        assert!(
            matches!(
                connects(&mut policy, refused).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{refused}"
        );
    }
    assert!(policy.rules.may_resolve("x.example.com"));
    assert!(!policy.rules.may_resolve("example.com"));
    for bad in [
        "*.1.2.3.4:1",
        "*.:1",
        "*.*.example.com:1",
        "a*b:1",
        "*a.example.com:1",
        "10.0.0.1/8:1",
        "10.0.0.0/33:1",
        "10.0.0.0/08:1",
        "[fd00::/129]:1",
        "10.0.0.0/x:1",
    ] {
        assert!(Pattern::parse(bad).is_err(), "{bad}");
    }
    for (written, text) in [
        ("*.Example.COM.:443", "*.example.com:443"),
        ("10.0.0.0/8:5432", "10.0.0.0/8:5432"),
        ("[fd00::/8]:*", "[fd00::/8]:*"),
        ("2852039166:80", "169.254.169.254:80"),
    ] {
        assert_eq!(Pattern::parse(written).unwrap().text(), text, "{written}");
    }
}

/// A declaration meets the grant under the classes: a wildcard never
/// lets a declared private address through; networks and label
/// wildcards meet as the narrower.
#[test]
fn intersections_respect_address_classes() {
    let meet = |a: &str, b: &str| {
        Pattern::parse(a)
            .unwrap()
            .intersect(&Pattern::parse(b).unwrap())
            .map(|p| p.text())
    };
    assert_eq!(meet("*:443", "10.0.0.5:443"), None);
    assert_eq!(meet("*:443", "169.254.169.254:443"), None);
    assert_eq!(meet("*:443", "1.2.3.4:443").as_deref(), Some("1.2.3.4:443"));
    assert_eq!(
        meet("10.0.0.0/8:*", "10.1.0.0/16:5432").as_deref(),
        Some("10.1.0.0/16:5432")
    );
    assert_eq!(meet("10.0.0.0/8:*", "192.168.0.0/16:*"), None);
    assert_eq!(
        meet("10.0.0.0/8:*", "10.0.0.5:5432").as_deref(),
        Some("10.0.0.5:5432")
    );
    assert_eq!(meet("169.254.0.0/16:*", "169.254.169.254:80"), None);
    assert_eq!(
        meet("*.example.com:*", "api.example.com:443").as_deref(),
        Some("api.example.com:443")
    );
    assert_eq!(meet("*.example.com:*", "example.com:443"), None);
    assert_eq!(
        meet("*.example.com:*", "*.a.example.com:443").as_deref(),
        Some("*.a.example.com:443")
    );
    assert_eq!(
        meet("*:*", "*.example.com:443").as_deref(),
        Some("*.example.com:443")
    );
    assert_eq!(meet("*.example.com:*", "1.2.3.4:443"), None);
    // `*` met with a network or name admits only its global addresses.
    let wild_net = Pattern::parse("*:*")
        .unwrap()
        .intersect(&Pattern::parse("10.0.0.0/8:*").unwrap())
        .unwrap();
    assert!(!wild_net.admits_ip("10.0.0.1".parse().unwrap(), "10.0.0.1"));
    let wild_name = Pattern::parse("*:*")
        .unwrap()
        .intersect(&Pattern::parse("db.internal:*").unwrap())
        .unwrap();
    assert!(!wild_name.admits_ip("10.0.0.1".parse().unwrap(), "db.internal"));
    assert!(wild_name.admits_ip("1.2.3.4".parse().unwrap(), "db.internal"));
}

/// A publication spelled `localhost` is the loopback literal: the guest
/// sees its own port, never the host's; a name is refused.
#[tokio::test]
async fn publications_take_address_literals() {
    let mut policy = Policy::new(MemoryNetwork::new())
        .publish(80, "localhost:18089")
        .unwrap()
        .guest_addr("web")
        .unwrap();
    let listener = write(
        &mut policy,
        "tcp/listen",
        map([("port", Value::from(80i64))]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&mut policy, &format!("{listener}/local")).await,
        Some(Value::from("web:80"))
    );
    assert_eq!(policy.config().publish[0].host, "localhost:18089");
    assert!(Policy::new(()).publish(80, "web.example:8080").is_err());
    assert!(Policy::new(()).publish_udp(53, "db:53").is_err());
}

/// An ephemeral socket's policy-side queue counts against the buffer
/// budget.
#[tokio::test]
async fn ephemeral_sockets_count_against_the_buffer_budget() {
    let limits = Limits::default()
        .with_datagram_bytes(1024)
        .with_buffer_bytes(2048);
    let mut guest = Policy::new(MemoryNetwork::new()).limits(limits);
    let bind = map([("port", Value::from(0i64))]);
    write(&mut guest, "udp/bind", bind.clone()).await.unwrap();
    write(&mut guest, "udp/bind", bind.clone()).await.unwrap();
    assert!(matches!(
        write(&mut guest, "udp/bind", bind).await,
        Err(Error::ResourceLimit { .. })
    ));
}

/// The guest's view of each rule says which classes it can admit, so a
/// narrowed rule never reads more permissive than enforced; a rule that
/// admits nothing is not listed (nor enforced).
#[tokio::test]
async fn the_guest_reads_what_each_rule_admits() {
    let net = classes_network();
    let mut raw = net.clone();
    write(&mut raw, "tcp/listen", map([("port", Value::from(443i64))]))
        .await
        .unwrap();
    // A wildcard grant narrowed by a declaration of a name and a private
    // network: only the name, global-only, survives.
    let mut narrowed = Policy::new(net.clone())
        .allow("*:443")
        .unwrap()
        .declare_connect(["db.internal:443", "10.0.0.0/8:443"])
        .unwrap();
    assert_eq!(
        read(&mut narrowed, "policy/allow").await,
        Some(Value::Array(vec![rule("db.internal:443", &["global"])]))
    );
    for refused in ["db.internal:443", "10.0.0.1:443"] {
        assert!(
            matches!(
                write(&mut narrowed, "tcp/connect", to(refused)).await,
                Err(Error::PermissionDenied { .. })
            ),
            "{refused}"
        );
    }
    let mut grant = Policy::new(net)
        .allow("10.0.0.0/8:*")
        .unwrap()
        .allow("0.0.0.0/0:443")
        .unwrap()
        .allow("169.254.0.0/16:80")
        .unwrap()
        .allow("169.254.169.254:80")
        .unwrap()
        .allow("localhost:80")
        .unwrap()
        .allow("*.example.com:443")
        .unwrap();
    assert_eq!(
        read(&mut grant, "policy/allow").await,
        Some(Value::Array(vec![
            rule("10.0.0.0/8:*", &["private"]),
            rule("0.0.0.0/0:443", &["global", "private", "documentation"]),
            rule("169.254.169.254:80", &["metadata"]),
            rule("localhost:80", &["local"]),
            rule("*.example.com:443", &["global"]),
        ]))
    );
    assert!(net_meets_class(
        "2000::".parse().unwrap(),
        3,
        AddressClass::Global
    ));
    assert!(!net_meets_class(
        "fd00::".parse().unwrap(),
        8,
        AddressClass::Global
    ));
    assert!(net_meets_class(
        "fd00::".parse().unwrap(),
        8,
        AddressClass::Private
    ));
    crate::conformance::check_policy(&mut grant).await;
}
