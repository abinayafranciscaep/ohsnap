//! Fuzz every on-disk decoder: garbage in must give Err, never a panic,
//! an infinite loop or a giant allocation. Anything that decodes must
//! re-encode to bytes that decode to the same value.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(op) = ohsnap::meta::Op::decode(data) {
        assert_eq!(ohsnap::meta::Op::decode(&op.encode()).unwrap(), op);
    }
    if let Ok(st) = ohsnap::meta::MetaState::decode(data) {
        let _ = st.fsck();
        assert_eq!(ohsnap::meta::MetaState::decode(&st.encode()).unwrap(), st);
    }
    if let Ok(n) = ohsnap::merkle::TreeNode::decode(data) {
        assert_eq!(ohsnap::merkle::TreeNode::decode(&n.encode()).unwrap(), n);
    }
    let _ = ohsnap::engine::decode_checkpoint(data);
    let _ = ohsnap::format::Header::decode(data);
});
