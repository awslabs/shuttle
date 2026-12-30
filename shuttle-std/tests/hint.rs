use shuttle_std::{hint, thread};

#[test]
fn spin_loop_yields_to_another_thread() {
    shuttle_schedulers::check(|| {
        thread::scope(|scope| {
            let child = scope.spawn(|| {});
            assert!(!child.is_finished());

            // The round-robin scheduler runs the child at the next scheduling point.
            hint::spin_loop();
            assert!(child.is_finished());
        });
    });
}

#[test]
fn black_box_works_outside_a_shuttle_execution() {
    assert_eq!(hint::black_box(42), 42);
}
