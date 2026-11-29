//! Every provider through the conformance suite.

use crate::conformance::{check_network, Target};
use crate::{Limits, MemoryNetwork, Policy, Switch, Union};

fn limits() -> Limits {
    Limits::default().with_listeners(4)
}

#[tokio::test]
async fn memory_network() {
    let net = MemoryNetwork::with_limits(limits());
    check_network(
        &net,
        &net,
        &Target::new("127.0.0.1").with_listener_budget(4),
    )
    .await;
}

#[tokio::test]
async fn memory_network_on_one_address_by_name() {
    let net = MemoryNetwork::new()
        .with_interface("eth0", ["10.0.0.2"])
        .with_name("self", ["10.0.0.2"]);
    check_network(&net, &net, &Target::new("self").with_addr("10.0.0.2")).await;
    check_network(&net, &net, &Target::new("localhost").with_addr("127.0.0.1")).await;
}

#[tokio::test]
async fn switch_endpoints() {
    let switch = Switch::with_limits(limits());
    let web = switch.endpoint("web").unwrap();
    let client = switch.endpoint("client").unwrap();
    check_network(&web, &client, &Target::new("web").with_listener_budget(4)).await;
    // An endpoint reaches itself over loopback and by its own name.
    check_network(&web, &web, &Target::new("127.0.0.1")).await;
    check_network(&client, &client, &Target::new("client")).await;
}

#[tokio::test]
async fn policy_over_memory() {
    // A wildcard never admits loopback: the rule names it.
    let policy = Policy::new(MemoryNetwork::with_limits(limits()))
        .allow_unpublished(true)
        .allow("127.0.0.1:*")
        .unwrap();
    check_network(
        &policy,
        &policy,
        &Target::new("127.0.0.1").with_listener_budget(4),
    )
    .await;
}

#[tokio::test]
async fn union_of_switch_and_memory() {
    let switch = Switch::with_limits(limits());
    let memory = MemoryNetwork::with_limits(limits());
    let union = Union::new(switch.endpoint("web").unwrap(), memory.clone());
    // Reached over the switch (the A side)...
    let client = switch.endpoint("client").unwrap();
    check_network(&union, &client, &Target::new("web").with_listener_budget(4)).await;
    // ...and over the memory network (the B side).
    check_network(&union, &memory, &Target::new("127.0.0.1")).await;
    // A union is itself a provider: connecting out of it, and into it.
    check_network(&client, &union, &Target::new("client")).await;
}

#[tokio::test]
async fn resume_over_a_union() {
    let switch = Switch::with_limits(limits());
    let resume = crate::Resume::new(Union::new(
        switch.endpoint("web").unwrap(),
        Policy::new(MemoryNetwork::new()),
    ));
    let client = switch.endpoint("client").unwrap();
    check_network(
        &resume,
        &client,
        &Target::new("web").with_listener_budget(4),
    )
    .await;
    check_network(&resume, &resume, &Target::new("127.0.0.1")).await;
}

/// A block's full view (`Resume(Union(endpoint, Policy))`) serves one
/// `policy`: the policy's guest view with the endpoint's links beside its
/// own, at every layer alike.
#[tokio::test]
async fn every_layer_serves_one_policy() {
    use structfs_core_store::{DetachedReader, NoCodec, Path, Value};
    async fn policy<S: DetachedReader>(s: &mut S) -> Value {
        s.read_detached(&Path::parse("policy").unwrap())
            .await
            .unwrap()
            .unwrap()
            .into_value(&NoCodec)
            .unwrap()
    }
    let switch = Switch::new();
    let endpoint = switch.endpoint("web").unwrap();
    endpoint.link("database", "db").unwrap();
    let _db = switch.endpoint("db").unwrap();
    let edge = Policy::new(MemoryNetwork::new())
        .allow("*:443")
        .unwrap()
        .link("cache", "10.0.0.9")
        .unwrap()
        .publish(80, "127.0.0.1:8080")
        .unwrap();
    let mut alone = edge.clone();
    let mut union = Union::new(endpoint, edge);
    let mut resume = crate::Resume::new(union.clone());
    let expected = policy(&mut alone).await;
    let Value::Map(mut expected) = expected else {
        panic!()
    };
    expected.insert(
        "links".into(),
        crate::schema::map([
            ("cache", Value::Bool(true)),
            ("database", Value::Bool(true)),
        ]),
    );
    // The policy refuses an unpublished listen; the switch side opens it.
    assert_eq!(expected.get("allow_unpublished"), Some(&Value::Bool(false)));
    expected.insert("allow_unpublished".into(), Value::Bool(true));
    let expected = Value::Map(expected);
    assert_eq!(policy(&mut union).await, expected);
    assert_eq!(policy(&mut resume).await, expected);
}

#[cfg(feature = "edge")]
mod edge {
    use super::*;
    use crate::{Edge, EdgeConfig};

    /// A loopback TCP port in use but never listening, held for the run:
    /// the local port of an open outbound connection. A connect to it is
    /// refused (no listener answers the SYN; a bound-but-unlistened socket
    /// would drop it on some hosts), and no parallel test can take the port
    /// meanwhile — a freed port could be, which made refusal racy.
    fn refusing() -> ((std::net::TcpStream, std::net::TcpStream), u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let port = client.local_addr().unwrap().port();
        ((client, server), port)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edge_on_loopback() {
        let edge = Edge::with_config(
            tokio::runtime::Handle::current(),
            EdgeConfig::default().with_limits(limits()),
        );
        let (_held, refused) = refusing();
        let target = Target::new("127.0.0.1")
            .with_addr("127.0.0.1")
            .with_listener_budget(4)
            .with_refused_port(refused);
        check_network(&edge, &edge, &target).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn policy_over_edge() {
        let edge = Edge::new(tokio::runtime::Handle::current());
        let policy = Policy::new(edge)
            .allow_unpublished(true)
            .allow("127.0.0.1:*")
            .unwrap();
        let (_held, refused) = refusing();
        check_network(
            &policy,
            &policy,
            &Target::new("127.0.0.1")
                .with_addr("127.0.0.1")
                .with_refused_port(refused),
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edge_on_a_current_thread_runtime() {
        let edge = Edge::new(tokio::runtime::Handle::current());
        let (_held, refused) = refusing();
        check_network(
            &edge,
            &edge,
            &Target::new("localhost")
                .with_addr("127.0.0.1")
                .with_refused_port(refused),
        )
        .await;
    }

    /// The refusing port refuses, every time (the old free-then-connect
    /// check raced parallel tests for the freed port).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_unlistened_port_refuses_deterministically() {
        let (_held, port) = refusing();
        for _ in 0..20 {
            let refused = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        }
    }
}
