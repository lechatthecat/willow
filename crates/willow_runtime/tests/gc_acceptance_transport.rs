#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

#[path = "../examples/gc_acceptance/transport/encoding.rs"]
mod transport;

#[test]
fn gc_acceptance_spool_propagates_write_errors() {
    struct Limited(usize);
    impl std::io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            let count = self.0.min(bytes.len());
            self.0 -= count;
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for capacity in [0, 1, 4, 9] {
        assert_eq!(
            transport::words(&mut Limited(capacity), 1, &[42, 43])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::StorageFull
        );
    }
    let mut output = Vec::new();
    transport::words(&mut output, 1, &[42, 43]).unwrap();
    assert_eq!(
        output,
        [
            vec![1],
            42_u64.to_le_bytes().to_vec(),
            43_u64.to_le_bytes().to_vec()
        ]
        .concat()
    );
}
