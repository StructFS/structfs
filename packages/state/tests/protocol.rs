use structfs_core_store::{Codec, Value};
use structfs_serde_store::{from_value, to_value, CodecProfile, ValueCodec};
use structfs_state::*;
#[test]
fn portable_protocol_preserves_values_and_typed_expiry_across_profiles() {
    let request = Request::new(Command::Batch {
        expected: None,
        mutations: vec![
            Mutation::Set {
                path: "payload".into(),
                value: Value::Bytes(vec![0, 255]),
            },
            Mutation::Set {
                path: "counter".into(),
                value: Value::Unsigned(u64::MAX),
            },
        ],
    });
    let value = to_value(&request).unwrap();
    for profile in [
        CodecProfile::ValueJson,
        CodecProfile::Cbor,
        CodecProfile::Flexbuffers,
    ] {
        let codec = ValueCodec::new(profile);
        let data = codec.encode(&value, &profile.format()).unwrap();
        let decoded: Request = from_value(codec.decode(&data, &profile.format()).unwrap()).unwrap();
        assert_eq!(to_value(&decoded).unwrap(), value);
        let reply: Reply<ChangePage> = Reply::Error(Fault::CursorExpired {
            earliest: Token::new("test", u64::MAX),
        });
        let decoded: Reply<ChangePage> = from_value(
            codec
                .decode(
                    &codec
                        .encode(&to_value(&reply).unwrap(), &profile.format())
                        .unwrap(),
                    &profile.format(),
                )
                .unwrap(),
        )
        .unwrap();
        assert!(
            matches!(decoded,Reply::Error(Fault::CursorExpired{earliest}) if earliest.revision==u64::MAX)
        );
    }
}

/// Pages keep the 0.4 wire form: `items`/`next`/`done` at the top level,
/// with a snapshot page's `token` beside them.
#[test]
fn page_wire_forms_are_flat() {
    let token = Token::new("e", 3);
    let snapshot = SnapshotPage::new(
        token.clone(),
        structfs_service::Page::new(
            vec![Node::new(vec!["a".into()], Value::Integer(1))],
            1,
            true,
        ),
    );
    let value = to_value(&snapshot).unwrap();
    let Value::Map(map) = &value else {
        panic!("snapshot page is a map")
    };
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["done", "items", "next", "token"]);
    let back: SnapshotPage = from_value(value).unwrap();
    assert_eq!(back.token, token);
    assert_eq!(back.page.next, 1);
    assert!(back.page.done);

    let changes: ChangePage = structfs_service::Page::new(vec![], token.clone(), false);
    let value = to_value(&changes).unwrap();
    let Value::Map(map) = &value else {
        panic!("change page is a map")
    };
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["done", "items", "next"]);
    let back: ChangePage = from_value(value).unwrap();
    assert_eq!(back.next, token);
}
