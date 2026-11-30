//! Drive capacity is a requested input, not a hint silently discarded.
use microvm::{
    Artifact, hash,
    spec::{Machine, Root, Spec},
};
#[tokio::test]
async fn explicit_capacity_is_honored_and_too_small_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    std::fs::write(&image, b"synthetic image").unwrap();
    let mut spec = Spec::new(
        Machine {
            cpus: 1,
            memory_mib: 128,
        },
        Root::Image {
            image: Artifact {
                path: image,
                version: None,
                sha256: hash::sha256_bytes(b"synthetic image"),
            },
            layers: vec![],
            keep_upper: None,
        },
        vec!["true".into()],
        "/job/tree",
        1000,
    );
    spec.disk_mib = Some(64);
    spec.validate().unwrap();
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let drive =
        microvm::drive::prepare(&spec, &run, vec![], microvm_guest::PortsOver::Vsock, vec![])
            .await
            .unwrap();
    assert_eq!(drive.size_mib(), 64);
    assert_eq!(std::fs::metadata(drive.path()).unwrap().len(), 64 << 20);
    spec.disk_mib = Some(63);
    assert!(spec.validate().is_err());
    spec.disk_mib = Some(u64::MAX);
    assert!(spec.validate().is_err());
}
