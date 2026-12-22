//! A killed buffer stays addressable while Lisp holds its object (GNU keeps
//! `buffer-live-p' nil, `buffer-name' nil and `buffer-last-name' for it), and
//! is garbage once nothing does. `garbage-collect' must free the killed
//! buffer's record and its registry entry in that second case.

use crate::emacs_core::eval::Context;
use neovm_value::value::buffer_vocab::BufferId;

/// Create the buffer NAME, kill it, and return its id. Only the id survives
/// on the Rust side, so nothing here roots the buffer object.
fn create_and_kill(ev: &mut Context, name: &str) -> BufferId {
    let id = ev
        .eval_str(&format!("(get-buffer-create {name:?})"))
        .expect("get-buffer-create should evaluate")
        .as_buffer_id()
        .expect("get-buffer-create returns a buffer");
    ev.eval_str(&format!("(kill-buffer {name:?})"))
        .expect("kill-buffer should evaluate");
    id
}

/// Whether the manager still holds a killed-buffer record for ID, and
/// whether the heap's buffer registry still holds its object.
fn retained(ev: &Context, id: BufferId) -> (bool, bool) {
    (
        ev.buffer_manager()
            .dead_buffer_last_name_value(id)
            .is_some(),
        ev.tagged_heap().buffer_value(id).is_some(),
    )
}

#[test]
fn garbage_collect_reclaims_a_killed_buffer_nothing_refers_to() {
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    let id = create_and_kill(&mut ev, "killed-roots-orphan");
    assert_eq!(retained(&ev, id), (true, true));

    ev.eval_str("(garbage-collect)")
        .expect("garbage-collect should evaluate");
    assert_eq!(retained(&ev, id), (false, false));
}

#[test]
fn a_killed_buffer_a_global_holds_keeps_identity_and_last_name_across_garbage_collect() {
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    let held = ev
        .eval_str(
            r#"(progn
                 (setq killed-roots-held (get-buffer-create "killed-roots-held"))
                 (setq killed-roots-list (list killed-roots-held))
                 (kill-buffer killed-roots-held)
                 killed-roots-held)"#,
        )
        .expect("setup should evaluate");
    let id = held.as_buffer_id().expect("a buffer");
    let orphan = create_and_kill(&mut ev, "killed-roots-orphan");

    let result = ev
        .eval_str(
            r#"(progn
                 (garbage-collect)
                 (list (buffer-live-p killed-roots-held)
                       (buffer-name killed-roots-held)
                       (buffer-last-name killed-roots-held)
                       (eq killed-roots-held (car killed-roots-list))
                       (prin1-to-string killed-roots-held)))"#,
        )
        .expect("queries should evaluate");
    assert_eq!(
        crate::emacs_core::print::print_value(&result),
        r##"(nil nil "killed-roots-held" t "#<killed buffer>")"##
    );
    assert_eq!(retained(&ev, id), (true, true));
    assert_eq!(
        ev.tagged_heap().buffer_value(id).map(|value| value.bits()),
        Some(held.bits()),
        "the registry must keep the same object for a buffer Lisp still holds"
    );
    assert_eq!(retained(&ev, orphan), (false, false));
}

#[test]
fn two_thousand_create_and_kill_cycles_leave_no_killed_buffer_records_after_garbage_collect() {
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    // No automatic cycle may run during setup: the explicit collection
    // below must be the one that frees these records.
    // SAFETY: test-only owner-thread heap setup through the non-swappable
    // mutable accessor contract; the view is used in place.
    unsafe { ev.tagged_heap_mut() }.set_gc_threshold(usize::MAX / 2);
    let ids: Vec<BufferId> = (0..2000)
        .map(|i| create_and_kill(&mut ev, &format!("killed-roots-{i}")))
        .collect();
    let count = |ev: &Context| ids.iter().filter(|id| retained(ev, **id).0).count();
    assert_eq!(count(&ev), 2000);

    ev.eval_str("(garbage-collect)")
        .expect("garbage-collect should evaluate");
    assert_eq!(count(&ev), 0);
    assert!(
        ids.iter().all(|id| !retained(&ev, *id).1),
        "no registry entry may outlive its killed buffer"
    );
}

#[test]
fn garbage_collect_keeps_killed_buffers_an_active_buffer_list_cursor_can_reach() {
    // GNU's FOR_EACH_LIVE_BUFFER walk (e.g. unlock_all_files) holds the
    // removed cons of a buffer killed under it, so a collection during the
    // walk cannot free that buffer. The native cursor holds only ids.
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    let create = |ev: &mut Context, name: &str| {
        ev.eval_str(&format!("(get-buffer-create {name:?})"))
            .expect("get-buffer-create should evaluate")
            .as_buffer_id()
            .expect("get-buffer-create returns a buffer")
    };
    let a = create(&mut ev, "killed-roots-cursor-a");
    let b = create(&mut ev, "killed-roots-cursor-b");
    let mut cursor = ev.buffer_manager_mut().buffer_list_cursor();
    assert!(cursor.any(|id| id == a));

    ev.eval_str(
        r#"(progn
             (kill-buffer "killed-roots-cursor-a")
             (kill-buffer "killed-roots-cursor-b")
             (garbage-collect))"#,
    )
    .expect("kill and collect should evaluate");
    assert_eq!(retained(&ev, a), (true, true));
    assert_eq!(cursor.next(), Some(b));
    assert_eq!(retained(&ev, b), (true, true));

    drop(cursor);
    ev.eval_str("(garbage-collect)")
        .expect("garbage-collect should evaluate");
    assert_eq!(retained(&ev, a), (false, false));
    assert_eq!(retained(&ev, b), (false, false));
}

/// Drive automatic collections through the evaluator's safe points until
/// CYCLES of them have completed. No `garbage-collect` call is involved.
fn drive_automatic_cycles(ev: &mut Context, cycles: u64) {
    // SAFETY: test-only owner-thread heap setup through the non-swappable
    // mutable accessor contract; the view is used in place.
    unsafe { ev.tagged_heap_mut() }.set_gc_threshold(1);
    let target = ev.gc_count_for_test() + cycles;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while ev.gc_count_for_test() < target && std::time::Instant::now() < deadline {
        ev.eval_str_each("(make-list 64 0)");
        ev.gc_safe_point();
    }
    assert!(
        ev.gc_count_for_test() >= target,
        "{cycles} automatic cycles must complete"
    );
}

/// The automatic collector, not only an explicit `garbage-collect', must
/// free killed buffers nothing refers to. A daemon that kills temp buffers
/// otherwise keeps every one of them, and the slot values each holds, as a
/// root for as long as it runs.
#[test]
fn automatic_collections_reclaim_killed_buffers_and_keep_a_held_one() {
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    let held = ev
        .eval_str(
            r#"(progn
                 (setq killed-roots-auto-held (get-buffer-create "killed-roots-auto-held"))
                 (kill-buffer killed-roots-auto-held)
                 killed-roots-auto-held)"#,
        )
        .expect("setup should evaluate");
    let held_id = held.as_buffer_id().expect("a buffer");
    let ids: Vec<BufferId> = (0..500)
        .map(|i| create_and_kill(&mut ev, &format!("killed-roots-auto-{i}")))
        .collect();
    let count = |ev: &Context| ids.iter().filter(|id| retained(ev, **id).0).count();
    assert_eq!(count(&ev), 500);

    // More cycles than `NEOVM_GC_MAJOR_MAX_MINORS' (64), so at least one
    // automatic major runs whatever the pacing decides.
    let concurrent_before = ev.tagged_heap().handshake_stats().start_count;
    drive_automatic_cycles(&mut ev, 70);
    assert!(
        ev.tagged_heap().handshake_stats().start_count > concurrent_before,
        "at least one of these cycles must take the concurrent path"
    );
    assert_eq!(count(&ev), 0, "automatic cycles must free unreferenced killed buffers");
    assert!(
        ids.iter().all(|id| !retained(&ev, *id).1),
        "no registry entry may outlive its killed buffer"
    );
    assert_eq!(retained(&ev, held_id), (true, true));
    let result = ev
        .eval_str(
            r#"(list (buffer-live-p killed-roots-auto-held)
                     (buffer-last-name killed-roots-auto-held))"#,
        )
        .expect("queries should evaluate");
    assert_eq!(
        crate::emacs_core::print::print_value(&result),
        r#"(nil "killed-roots-auto-held")"#
    );
}

/// A held killed indirect buffer keeps its killed base: GNU `mark_buffer`
/// marks `base_buffer`, so `buffer-base-buffer' still answers the same
/// object, and that object keeps its `buffer-last-name'.
#[test]
fn automatic_collections_keep_the_killed_base_of_a_held_killed_indirect_buffer() {
    crate::test_utils::init_test_tracing();
    let mut ev = crate::test_utils::new_context();
    let base = ev
        .eval_str(
            r#"(progn
                 (setq killed-roots-indirect
                       (make-indirect-buffer
                        (get-buffer-create "killed-roots-base") "killed-roots-indirect"))
                 (setq killed-roots-base-seen (buffer-base-buffer killed-roots-indirect))
                 (kill-buffer killed-roots-indirect)
                 (kill-buffer "killed-roots-base")
                 (prog1 killed-roots-base-seen (setq killed-roots-base-seen nil)))"#,
        )
        .expect("setup should evaluate");
    let base_id = base.as_buffer_id().expect("a buffer");
    // The test keeps only the bits, which do not root the object; the
    // comparison below shows the registry kept that same object.
    let base_bits = base.bits();
    drive_automatic_cycles(&mut ev, 70);
    assert_eq!(retained(&ev, base_id), (true, true));
    assert_eq!(
        ev.tagged_heap().buffer_value(base_id).map(|value| value.bits()),
        Some(base_bits),
        "the base's registry entry must keep its original object"
    );
    let result = ev
        .eval_str(
            r#"(let ((b (buffer-base-buffer killed-roots-indirect)))
                 (list (bufferp b) (buffer-live-p b) (buffer-last-name b)))"#,
        )
        .expect("queries should evaluate");
    assert_eq!(
        crate::emacs_core::print::print_value(&result),
        r#"(t nil "killed-roots-base")"#
    );

    // With the indirect buffer gone too, both are garbage.
    ev.eval_str("(setq killed-roots-indirect nil)")
        .expect("drop should evaluate");
    drive_automatic_cycles(&mut ev, 140);
    assert_eq!(retained(&ev, base_id), (false, false));
}
