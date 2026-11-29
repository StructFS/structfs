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

#[cfg(feature = "edge")]
mod edge {
    use super::*;
    use crate::{Edge, EdgeConfig};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edge_on_loopback() {
        let edge = Edge::with_config(
            tokio::runtime::Handle::current(),
            EdgeConfig::default().with_limits(limits()),
        );
        let target = Target::new("127.0.0.1")
            .with_addr("127.0.0.1")
            .with_listener_budget(4);
        check_network(&edge, &edge, &target).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn policy_over_edge() {
        let edge = Edge::new(tokio::runtime::Handle::current());
        let policy = Policy::new(edge)
            .allow_unpublished(true)
            .allow("127.0.0.1:*")
            .unwrap();
        check_network(
            &policy,
            &policy,
            &Target::new("127.0.0.1").with_addr("127.0.0.1"),
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edge_on_a_current_thread_runtime() {
        let edge = Edge::new(tokio::runtime::Handle::current());
        check_network(
            &edge,
            &edge,
            &Target::new("localhost").with_addr("127.0.0.1"),
        )
        .await;
    }
}
