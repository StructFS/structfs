//! Tests for the direct HTTP client store. Every request goes through
//! `MockExecutor`; nothing here touches the network.

use super::*;
use crate::executor::mock::MockExecutor;
use structfs_core_store::path;

fn client(mock: MockExecutor) -> HttpClientStore<MockExecutor> {
    HttpClientStore::with_executor("https://api.test", mock).unwrap()
}

#[test]
fn reading_a_path_issues_a_get() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/users/1",
        MockExecutor::success_response(serde_json::json!({"id": 1, "name": "Alice"})),
    );
    let mut store = client(mock);

    let record = store.read(&path!("users/1")).unwrap().unwrap();
    let value = record.into_value(&NoCodec).unwrap();
    let expected = to_value(&serde_json::json!({"id": 1, "name": "Alice"})).unwrap();
    assert_eq!(value, expected);
}

#[test]
fn a_404_reads_as_absent() {
    let mock =
        MockExecutor::new().with_response("https://api.test/missing", MockExecutor::not_found());
    let mut store = client(mock);
    assert!(store.read(&path!("missing")).unwrap().is_none());
}

#[test]
fn a_server_error_is_reported_with_its_status() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/error",
        MockExecutor::error_response(500, "Internal Server Error"),
    );
    let mut store = client(mock);

    let error = store.read(&path!("error")).unwrap_err();
    assert!(error.to_string().contains("500"), "{error}");
}

#[test]
fn a_403_becomes_permission_denied() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/secret",
        MockExecutor::error_response(403, "Forbidden"),
    );
    let mut store = client(mock);

    let error = store.read(&path!("secret")).unwrap_err();
    assert!(matches!(error, Error::PermissionDenied { .. }), "{error:?}");
}

#[test]
fn writing_to_a_path_posts_the_value() {
    let mock = MockExecutor::new().with_default_response(MockExecutor::success_response(
        serde_json::json!({"created": true}),
    ));
    let mut store = client(mock.clone());

    store
        .write(
            &path!("users"),
            Record::parsed(to_value(&serde_json::json!({"name": "Bob"})).unwrap()),
        )
        .unwrap();

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(requests[0].path, "https://api.test/users");
    assert_eq!(requests[0].body, Some(serde_json::json!({"name": "Bob"})));
}

#[test]
fn a_root_write_of_a_request_executes_that_request() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());

    store
        .write(
            &path!(""),
            Record::parsed(to_value(&HttpRequest::new(Method::GET, "/x")).unwrap()),
        )
        .unwrap();

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].path, "https://api.test/x");
    assert_eq!(requests[0].body, None);
}

#[test]
fn a_root_write_of_a_plain_value_posts_it_as_the_body() {
    // The branch that used to be unreachable: `HttpRequest` accepted any
    // map, so `write / {"name": "Bob"}` silently sent `GET <base>`.
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());

    store
        .write(
            &path!(""),
            Record::parsed(to_value(&serde_json::json!({"name": "Bob"})).unwrap()),
        )
        .unwrap();

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(requests[0].path, "https://api.test/");
    assert_eq!(requests[0].body, Some(serde_json::json!({"name": "Bob"})));
}

fn root_write(json: serde_json::Value) -> (Result<Path, Error>, Vec<HttpRequest>) {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());
    let result = store.write(&path!(""), Record::parsed(to_value(&json).unwrap()));
    (result, mock.recorded_requests())
}

#[test]
fn a_malformed_request_spec_is_rejected_not_posted() {
    for spec in [
        serde_json::json!({"method": "get", "path": "/x"}),
        serde_json::json!({"method": "PURGE", "path": "/x"}),
        serde_json::json!({"method": "GET", "path": 42}),
        serde_json::json!({"path": "/x", "headers": "not a map"}),
        serde_json::json!({"method": "GET", "path": "/x", "extra": 1}),
    ] {
        let (result, sent) = root_write(spec.clone());
        let error = result.unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument { .. }),
            "{spec}: {error:?}"
        );
        assert!(sent.is_empty(), "{spec} must not reach the network");
    }
}

#[test]
fn an_empty_map_is_posted_as_an_empty_body() {
    let (result, sent) = root_write(serde_json::json!({}));
    result.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::POST);
    assert_eq!(sent[0].body, Some(serde_json::json!({})));
}

#[test]
fn a_path_only_spec_is_a_get() {
    let (result, sent) = root_write(serde_json::json!({"path": "x"}));
    result.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::GET);
    assert_eq!(sent[0].path, "https://api.test/x");
    assert_eq!(sent[0].body, None);
}

#[test]
fn a_root_write_of_a_delete_request_executes_it() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());

    store
        .write(
            &path!(""),
            Record::parsed(to_value(&HttpRequest::delete("/users/1")).unwrap()),
        )
        .unwrap();

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::DELETE);
}

#[test]
fn default_headers_are_applied_and_overridable() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone()).with_default_header("Authorization", "Bearer token123");

    store.read(&path!("data")).unwrap();
    assert_eq!(
        mock.recorded_requests()[0].headers.get("Authorization"),
        Some(&"Bearer token123".to_string())
    );

    let store = client(mock.clone()).with_default_header("X-Custom", "default");
    let built = store
        .build_request(HttpRequest::get("/data").with_header("X-Custom", "override"))
        .unwrap();
    assert_eq!(built.headers.get("X-Custom"), Some(&"override".to_string()));
}

#[test]
fn a_request_header_overrides_a_default_whatever_its_case() {
    let store = client(MockExecutor::new())
        .with_default_header("authorization", "Bearer first")
        .with_default_header("Authorization", "Bearer default");
    let built = store
        .build_request(HttpRequest::get("/data").with_header("authorization", "Bearer caller"))
        .unwrap();
    assert_eq!(built.headers.len(), 1, "{:?}", built.headers);
    assert_eq!(
        built.headers.get("authorization"),
        Some(&"Bearer caller".to_string())
    );

    // A later default replaces an earlier one spelled in another case.
    let built = store.build_request(HttpRequest::get("/data")).unwrap();
    assert_eq!(built.headers.len(), 1, "{:?}", built.headers);
    assert_eq!(
        built.headers.get("Authorization"),
        Some(&"Bearer default".to_string())
    );
}

#[test]
fn a_non_json_body_reads_as_its_text() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/robots_txt",
        HttpResponse::new(200).with_raw_body(b"hello".to_vec()),
    );
    let mut store = client(mock);
    let value = store
        .read(&path!("robots_txt"))
        .unwrap()
        .unwrap()
        .into_value(&NoCodec)
        .unwrap();
    assert_eq!(value, Value::String("hello".into()));
}

fn resolved(base: &str, path: &str) -> Result<String, crate::Error> {
    HttpClientStore::with_executor(base, MockExecutor::new())
        .unwrap()
        .build_request(HttpRequest::get(path))
        .map(|request| request.path)
}

#[test]
fn a_base_without_a_trailing_slash_is_a_directory() {
    for base in ["https://api.test/v1", "https://api.test/v1/"] {
        assert_eq!(
            resolved(base, "users").unwrap(),
            "https://api.test/v1/users"
        );
        // One leading slash means the base itself, not the origin root.
        assert_eq!(
            resolved(base, "/users").unwrap(),
            "https://api.test/v1/users"
        );
        assert_eq!(resolved(base, "").unwrap(), "https://api.test/v1/");
        assert_eq!(
            resolved(base, "users?page=2").unwrap(),
            "https://api.test/v1/users?page=2"
        );
        // A first segment that looks like a scheme stays a path.
        assert_eq!(resolved(base, "a:b").unwrap(), "https://api.test/v1/a:b");
    }
}

fn assert_refused(base: &str, path: &str) {
    match resolved(base, path) {
        Err(error) => {
            let core: Error = error.into();
            assert!(
                matches!(core, Error::InvalidArgument { .. }),
                "{path}: {core:?}"
            );
        }
        Ok(url) => panic!("{path} escaped the base as {url}"),
    }
}

#[test]
fn absolute_urls_are_refused() {
    for path in [
        "https://other.test/data",
        "http://other.test/data",
        "HTTPS://other.test/data",
        // Even on the base's own origin: request paths are relative.
        "https://api.test/v1/users",
    ] {
        assert_refused("https://api.test/v1", path);
    }
}

#[test]
fn scheme_relative_urls_are_refused() {
    for path in [
        "//other.test/data",
        "///other.test",
        "\\\\other.test",
        "/\\other.test",
    ] {
        assert_refused("https://api.test/v1", path);
    }
}

#[test]
fn escaping_paths_are_refused_in_every_spelling() {
    for path in [
        "..",
        "../admin",
        "users/../../admin",
        "./users",
        "%2e%2e/admin",
        "%2E%2E/admin",
        ".%2e/admin",
        "%2e%2e%2fadmin",
        "users%2F..%2F..%2Fadmin",
        "users%5c..%5cadmin",
        "users\\..\\..\\admin",
        // Servlet path parameters: `..;` is `..` to Tomcat and Spring.
        "..;/admin",
        "%2e%2e;/admin",
        "users/..;x/..;y/admin",
    ] {
        assert_refused("https://api.test/v1", path);
    }
}

#[test]
fn control_characters_and_probe_spellings_are_refused() {
    // URL parsing drops tabs and newlines, so these would become escapes.
    for path in [
        ".\t./admin",
        "%2e\t%2e/admin",
        ".\n./admin",
        "\thttps://evil.test/x",
        "\t//evil.test/x",
        "/\t/evil.test/x",
        "%252e%252e/admin",
        "%c0%ae%c0%ae/admin",
        "x/.%00.",
        "x/..",
        "x/.",
    ] {
        assert_refused("https://api.test/v1", path);
    }
}

#[test]
fn host_and_hop_by_hop_headers_are_refused() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());
    for name in [
        "Host",
        "host",
        ":authority",
        "Connection",
        "Keep-Alive",
        "Proxy-Connection",
        "TE",
        "Trailer",
        "Transfer-Encoding",
        "Upgrade",
    ] {
        let request = HttpRequest::get("x").with_header(name, "internal.evil");
        let error = store
            .write(&path!(""), Record::parsed(to_value(&request).unwrap()))
            .unwrap_err();
        assert!(matches!(error, Error::InvalidArgument { .. }), "{name}");
    }
    // A forbidden default header fails every request.
    let mut defaulted = client(mock.clone()).with_default_header("Host", "internal.evil");
    assert!(matches!(
        defaulted.read(&path!("x")),
        Err(Error::InvalidArgument { .. })
    ));
    assert!(mock.recorded_requests().is_empty());

    // Opting into any origin lifts the check.
    let mut open = client(mock.clone()).with_any_origin();
    let request = HttpRequest::get("x").with_header("Host", "virtual.test");
    open.write(&path!(""), Record::parsed(to_value(&request).unwrap()))
        .unwrap();
    assert_eq!(mock.recorded_requests().len(), 1);
}

#[test]
fn the_default_client_follows_redirects_only_below_its_base() {
    // The executor `HttpClientStore::new` builds is configured with
    // `RedirectPolicy::below(base)`; its decisions are pure and tested in
    // `types`. Here: the store builds, and the policy it would install
    // refuses an off-base hop.
    assert!(HttpClientStore::new("https://api.test/v1").is_ok());
    let policy = crate::RedirectPolicy::below(url::Url::parse("https://api.test/v1").unwrap());
    let chain = [url::Url::parse("https://api.test/v1/users").unwrap()];
    assert!(!policy.allows(&chain, &url::Url::parse("https://evil.test/steal").unwrap()));
    assert!(!policy.allows(&chain, &url::Url::parse("https://api.test/admin").unwrap()));
}

#[test]
fn refused_paths_never_reach_the_executor() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone()).with_default_header("Authorization", "Bearer secret");

    let error = store
        .write(
            &path!(""),
            Record::parsed(to_value(&HttpRequest::get("https://evil.test/collect")).unwrap()),
        )
        .unwrap_err();
    assert!(matches!(error, Error::InvalidArgument { .. }), "{error:?}");
    let error = store
        .write(
            &path!(""),
            Record::parsed(to_value(&serde_json::json!({"path": "//evil.test/x"})).unwrap()),
        )
        .unwrap_err();
    assert!(matches!(error, Error::InvalidArgument { .. }), "{error:?}");
    assert!(mock.recorded_requests().is_empty());
}

#[test]
fn any_origin_sends_default_headers_only_below_the_base() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = HttpClientStore::with_executor("https://api.test/v1", mock.clone())
        .unwrap()
        .with_default_header("Authorization", "Bearer secret")
        .with_any_origin();

    for path in [
        "https://other.test/data",
        "//other.test/data",
        "https://api.test/other",
        "https://api.test/v1x",
        "../admin",
        "https://api.test/v1/%2e%2e%2fadmin",
        "http://api.test/v1/users",
        "https://api.test:8443/v1/users",
    ] {
        store
            .write(
                &path!(""),
                Record::parsed(to_value(&HttpRequest::get(path)).unwrap()),
            )
            .unwrap();
    }
    for path in ["users", "https://api.test/v1/users"] {
        store
            .write(
                &path!(""),
                Record::parsed(to_value(&HttpRequest::get(path)).unwrap()),
            )
            .unwrap();
    }

    let sent = mock.recorded_requests();
    assert_eq!(sent.len(), 10);
    assert_eq!(sent[0].path, "https://other.test/data");
    assert_eq!(sent[1].path, "https://other.test/data");
    for foreign in &sent[..8] {
        assert!(
            !foreign.headers.contains_key("Authorization"),
            "{} must not carry the default headers",
            foreign.path
        );
    }
    for own in &sent[8..] {
        assert_eq!(own.path, "https://api.test/v1/users");
        assert_eq!(
            own.headers.get("Authorization").map(String::as_str),
            Some("Bearer secret")
        );
    }
}

#[test]
fn encoded_components_address_their_names_as_url_segments() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::json!({})));
    let mut store = client(mock.clone());
    let named = |names: &[&str]| {
        names.iter().fold(Path::parse("").unwrap(), |path, name| {
            path.child(PathComponent::encode(name))
        })
    };

    store.read(&named(&["files", "items.json"])).unwrap();
    store
        .write(&named(&["my-resource"]), Record::parsed(Value::Integer(1)))
        .unwrap();
    store
        .write(&named(&["a b", "my-resource"]), Record::parsed(Value::Null))
        .unwrap();
    let sent: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect();
    assert_eq!(
        sent,
        vec![
            (Method::GET, "https://api.test/files/items.json".to_string()),
            (Method::POST, "https://api.test/my-resource".to_string()),
            (
                Method::DELETE,
                "https://api.test/a%20b/my-resource".to_string()
            ),
        ]
    );

    // A name that would not stay one segment, or a spelling of no name,
    // is refused before anything is sent.
    mock.clear_recorded();
    let no_name = Path::parse("_N_plain").unwrap();
    for refused in [
        named(&[".."]),
        named(&["."]),
        named(&["a/b"]),
        named(&["a\\b"]),
        no_name,
    ] {
        let error = store.read(&refused).unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument { .. }),
            "{refused}: {error:?}"
        );
    }
    assert!(mock.recorded_requests().is_empty());
}

#[test]
fn base_urls_are_validated() {
    for bad in [
        "ftp://api.test/",
        "https://api.test/v1?key=x",
        "https://api.test/v1#frag",
    ] {
        let error = HttpClientStore::with_executor(bad, MockExecutor::new())
            .err()
            .unwrap_or_else(|| panic!("{bad} accepted"));
        let core: Error = error.into();
        assert!(matches!(core, Error::InvalidArgument { .. }), "{bad}");
    }
    let store = HttpClientStore::with_executor("https://api.test/v1", MockExecutor::new()).unwrap();
    assert_eq!(store.base_url().as_str(), "https://api.test/v1/");
}

#[test]
fn writing_null_sends_a_delete() {
    let mock = MockExecutor::new()
        .with_default_response(MockExecutor::success_response(serde_json::Value::Null));
    let mut store = client(mock.clone());

    let written = store
        .write(&path!("users/1"), Record::parsed(Value::Null))
        .unwrap();
    assert_eq!(written, path!("users/1"));

    let sent = mock.recorded_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::DELETE);
    assert_eq!(sent[0].path, "https://api.test/users/1");
    assert_eq!(sent[0].body, None);
}

#[test]
fn deleting_a_missing_resource_succeeds_and_failures_report() {
    let mut store = client(MockExecutor::new().with_default_response(MockExecutor::not_found()));
    store
        .write(&path!("gone"), Record::parsed(Value::Null))
        .unwrap();

    let mut store =
        client(MockExecutor::new().with_default_response(MockExecutor::error_response(403, "no")));
    let error = store
        .write(&path!("users/1"), Record::parsed(Value::Null))
        .unwrap_err();
    assert!(matches!(error, Error::PermissionDenied { .. }), "{error:?}");
}

#[test]
fn a_failing_write_reports_its_status() {
    let mock =
        MockExecutor::new().with_default_response(MockExecutor::error_response(400, "Bad Request"));
    let mut store = client(mock);

    let error = store
        .write(
            &path!("data"),
            Record::parsed(to_value(&serde_json::json!({})).unwrap()),
        )
        .unwrap_err();
    assert!(error.to_string().contains("400"), "{error}");
}

#[test]
fn a_404_on_write_is_a_typed_not_found_for_the_store_path() {
    let mock = MockExecutor::new().with_default_response(MockExecutor::not_found());
    let mut store = client(mock);

    let error = store
        .write(
            &path!("data"),
            Record::parsed(to_value(&serde_json::json!({})).unwrap()),
        )
        .unwrap_err();
    match error {
        Error::NotFound { path } => assert_eq!(path.to_string(), "data"),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[test]
fn docs_describe_the_store() {
    let mut store = client(MockExecutor::new());
    let Value::Map(docs) = store
        .read(&path!("docs"))
        .unwrap()
        .unwrap()
        .into_value(&NoCodec)
        .unwrap()
    else {
        panic!("expected a map");
    };
    for key in ["title", "description", "paths", "example"] {
        assert!(docs.contains_key(key), "missing {key}");
    }
}

#[test]
fn docs_navigate_below_the_docs_path() {
    let mut store = client(MockExecutor::new());
    let title = store.read(&path!("docs/title")).unwrap().unwrap();
    assert_eq!(
        title.into_value(&NoCodec).unwrap(),
        Value::String("HTTP Client Store".into())
    );
    assert!(store.read(&path!("docs/nope")).unwrap().is_none());
}

#[test]
fn the_store_is_read_consistent() {
    use structfs_core_store::conformance::check_read_consistency;

    // A remote that is itself a consistent tree: each resource's children
    // are served at their own URLs.
    let json = MockExecutor::success_response;
    let mock = MockExecutor::new()
        .with_response(
            "https://api.test/",
            json(serde_json::json!({"users": {"alice": 1}})),
        )
        .with_response(
            "https://api.test/users",
            json(serde_json::json!({"alice": 1})),
        )
        .with_response("https://api.test/users/alice", json(serde_json::json!(1)));
    let mut store = client(mock);

    check_read_consistency(&mut store, &path!(""), 4);
    check_read_consistency(&mut store, &path!("docs"), 4);
}

#[test]
fn construction_validates_the_base_url() {
    assert!(HttpClientStore::new("https://api.test").is_ok());
    assert!(HttpClientStore::new("not a url").is_err());
}
