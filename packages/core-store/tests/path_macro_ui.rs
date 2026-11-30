//! Compile-fail tests pinning the `path!` macro's compile-time validation.

use structfs_core_store::{path, Path, PathComponent};

#[test]
fn compile_fail() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/compile_fail/*.rs");
}

macro_rules! at {
    ($($s:expr),*) => {
        path!($($s),*)
    };
}

#[test]
fn literals_forwarded_through_an_expr_fragment_stay_literals() {
    let name = PathComponent::try_new("alice").unwrap();
    assert_eq!(at!("users/alice"), Path::parse("users/alice").unwrap());
    assert_eq!(at!("users", 7, name), Path::parse("users/7/alice").unwrap());
}
