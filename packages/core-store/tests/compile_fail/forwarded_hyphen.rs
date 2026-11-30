macro_rules! at {
    ($s:expr) => {
        structfs_core_store::path!($s)
    };
}

fn main() {
    let _ = at!("gate/bad-name");
}
