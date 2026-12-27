use super::*;

// ── V1 restrictions, as the compiler driver reports them ─────────────────────

/// Perspective 28: a `lock` in a plain function compiles and runs: every
/// function runs on a task stack, and a contended acquisition parks it.
#[test]
fn lock_lower_28_sync_function_accepted() {
    let (out, ok) = compile_and_run(
        "fn helper(m: Mutex<i64>) { lock m as value { println(value); } }\nfn t(m: Mutex<i64>) { helper(m); }\nfn main() { let m = Mutex::new(7); helper(m); let h = spawn t(m); h.join(); }\n",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n7\n");
}

/// Perspective 29: E2604 — suspending inside the body would hold the lock
/// across an unbounded wait. This is the rule that keeps sections short and the
/// reason the lowering never has to handle a suspension mid-body.
#[test]
fn lock_lower_29_await_in_body_rejected() {
    assert_compile_error_contains(
        "fn main() { let m = Mutex::new(0); lock m as value { sleep(1); } }\n",
        &[
            "error[E2604]",
            "cannot suspend or block while holding a Willow lock",
        ],
    );
}

/// Cyclic nesting is rejected with acquisition witnesses.
#[test]
fn lock_lower_30_cyclic_acquisition_rejected() {
    assert_compile_error_contains(
        "fn main() { let a = Mutex::new(0); let b = Mutex::new(0); lock a as x { lock b as y {} } lock b as y { lock a as x {} } }",
        &["error[E2605]", "cycle"],
    );
}

/// Perspective 31: E0201 — the bare form is Mutex-only, and the diagnostic
/// points an `RwLock<T>` target at `lock read`/`lock write`.
#[test]
fn lock_lower_31_wrong_lock_type_rejected() {
    assert_compile_error_contains(
        "fn main() { let r = RwLock::new(0); lock r as value { println(value); } }\n",
        &["error[E0201]", "`lock` requires `Mutex<T>`", "lock read"],
    );
}

/// Perspective 32: E0102 — a shared view cannot be written through.
#[test]
fn lock_lower_32_read_binding_cannot_be_mut() {
    assert_compile_error_contains(
        "fn main() { let r = RwLock::new(0); lock read r as mut value { } }\n",
        &["error[E0102]", "cannot be `mut`"],
    );
}

/// Perspective 33: `lock`, `read` and `write` are contextual keywords. A program
/// written before the statement existed must keep compiling and running
/// unchanged — including one that declares a FUNCTION named `lock`.
#[test]
fn lock_lower_33_lock_read_write_remain_ordinary_identifiers() {
    let (out, ok) = compile_and_run(
        r#"
fn lock(n: i64) -> i64 { return n * 2; }
fn main() {
    let read = 1;
    let write = read + 1;
    let mut counter = lock(read + write);
    counter = counter + 1;
    println(counter);
    println(read + write);
}
"#,
    );
    assert!(ok, "contextual keywords broke a valid program: {out}");
    assert_eq!(out, "7\n3\n");
}

/// Perspective 34: cancelling a task that already loaded the protected value
/// uses the same cleanup order as every ordinary exit. The inner defer mutates
/// the frame-backed binding while ownership is held; cancellation must then
/// commit and release before the outer defer runs. The outer defer deliberately
/// waits for a contender to acquire the mutex, so the old
/// `inner -> outer -> release` ordering times out instead of being hidden by
/// nondeterministic output.
#[test]
fn lock_lower_34_held_cancellation_commits_releases_then_runs_outer_defer() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
fn victim(m: &mut Mutex<i64>, entered: &mut AtomicBool, contender_entered: &mut AtomicBool) {
    defer {
        while !contender_entered.load() { }
        println("outer");
    }
    lock m as mut value {
        defer {
            value = value + 10;
            println("inner");
        }
        value = 1;
        entered.store(true);
        while true {
            value = value;
        }
    }
}

fn contender(m: Mutex<i64>, entered: &mut AtomicBool) {
    lock m as value {
        entered.store(true);
    }
}

fn main() {
    let m = Mutex::new(0);
    let victim_entered = AtomicBool::new(false);
    let contender_entered = AtomicBool::new(false);
    let stopped = (match m { captured_argument0 => match victim_entered { captured_argument1 => match contender_entered { captured_argument2 => spawn (|| { let mut local_lock=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; victim(&mut local_lock, &mut local_channel1, &mut local_channel2) })() } } });
    while !victim_entered.load() {
        yield();
    }
    let next = (match m { captured_argument0 => match contender_entered { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; contender(captured_argument0, &mut local_channel1) })() } });
    stopped.cancel();
    match stopped.join_result() {
        Ok(_) => println("unexpected completion"),
        Err(Cancelled) => { }
    }
    next.join();
    lock m as value {
        println(value);
    }
}
"#,
        &[("WILLOW_TASK_BUDGET", "1"), ("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(15),
    );
    assert!(!timed_out, "cancel cleanup deadlocked: {out}");
    assert!(ok, "held cancellation cleanup failed: {out}");
    assert_eq!(out, "inner\nouter\n11\n");
}

/// Perspective 35: a GC-managed protected value is rooted by the lock binding
/// only until release. Keep the reader Task alive after its section, replace
/// the mutex value, then collect. If the old binding pointer remains in the
/// reader's async-frame slot, no object is reclaimable and `after < peak`
/// becomes false.
#[test]
fn lock_lower_35_release_clears_the_protected_gc_frame_slot() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
class Box { pub value: i64; }

fn read_then_stay_alive(m: Mutex<Box>, read_done: &mut AtomicBool, stop: &mut AtomicBool) {
    lock m as value {
        let observed = value.value;
    }
    read_done.store(true);
    let mut turns = 0;
    while !stop.load() {
        turns = turns + 1;
    }
}

fn main() {
    let m = Mutex::new(new Box(1));
    let read_done = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let reader = (match m { captured_argument0 => match read_done { captured_argument1 => match stop { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; read_then_stay_alive(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } });
    while !read_done.load() {
        yield();
    }

    lock m as mut value {
        value = new Box(2);
    }
    let peak = gc_allocated_bytes();
    gc_collect();
    let after = gc_allocated_bytes();
    println(after < peak);

    stop.store(true);
    reader.join();
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        std::time::Duration::from_secs(15),
    );
    assert!(!timed_out, "GC frame-slot lifetime test timed out: {out}");
    assert!(ok, "GC frame-slot lifetime test failed: {out}");
    assert_eq!(out, "true\n");
}

/// Perspective 36: cancellation can be requested while the contender's poll
/// is already running, immediately before a contended acquire. The synchronous
/// wait helper creates that ordering without a cooperative safepoint. Runtime
/// must return CANCELLED (no registration), and generated code must yield to
/// cancellation cleanup; treating it as LOST retries forever while the holder
/// waits for main and therefore makes this test time out.
#[test]
fn lock_lower_36_cancel_requested_before_contended_acquire_does_not_spin() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
fn wait_until_acquire(started: &mut AtomicBool, proceed: &mut Channel<i64>) {
    started.store(true);
    proceed.recv();
}

fn holder(m: Mutex<i64>, holding: &mut AtomicBool, release: &mut AtomicBool) {
    lock m as value {
        holding.store(true);
        while !release.load() { }
    }
}

fn contender(m: Mutex<i64>, started: &mut AtomicBool, proceed: &mut Channel<i64>) {
    (match started { captured_argument0 => match proceed { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; wait_until_acquire(&mut local_channel0, &mut local_channel1) })() } });
    lock m as value {
        println("unexpected acquisition");
    }
}

fn main() {
    let m = Mutex::new(0);
    let holding = AtomicBool::new(false);
    let release = AtomicBool::new(false);
    let started = AtomicBool::new(false);
    let proceed = Channel<i64>::new();

    let owner = (match m { captured_argument0 => match holding { captured_argument1 => match release { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; holder(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } });
    while !holding.load() {
        yield();
    }
    let stopped = (match m { captured_argument0 => match started { captured_argument1 => match proceed { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; contender(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } });
    while !started.load() {
        yield();
    }

    stopped.cancel();
    proceed.send(1);
    match stopped.join_result() {
        Ok(_) => println("unexpected completion"),
        Err(Cancelled) => println("cancelled"),
    }

    release.store(true);
    owner.join();
    println("done");
}
"#,
        &[("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(15),
    );
    assert!(
        !timed_out,
        "cancelled acquire retried instead of yielding: {out}"
    );
    assert!(ok, "cancel-before-acquire handling failed: {out}");
    assert_eq!(out, "cancelled\ndone\n");
}

/// Perspective 37: the E2604 gate follows synchronous user calls instead of
/// looking only for wait syntax physically inside the critical section. This
/// is the minimal helper-hidden Channel.recv shape that previously compiled
/// and could park while retaining the mutex.
#[test]
fn lock_lower_37_transitive_helper_wait_is_rejected() {
    assert_compile_error_contains(
        r#"
fn receive(ch: Channel<i64>) -> i64 {
    return ch.recv();
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    lock m as value {
        let got = receive(ch);
    }
}
"#,
        &[
            "error[E2604]",
            "cannot call a waiting helper while holding a Willow lock",
            "Channel.recv",
        ],
    );
}

/// Perspective 38: a default interface body is the implementation selected
/// for a class that does not override it. Its wait effect must reach the
/// interface-dispatch callsite inside the critical section.
#[test]
fn lock_lower_38_default_interface_body_wait_is_rejected() {
    assert_compile_error_contains(
        r#"
interface Receiver extends Send {
    fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

class Impl implements Receiver {}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    let receiver: Receiver = new Impl();
    lock m as value {
        receiver.run(ch);
    }
}
"#,
        &[
            "error[E2604]",
            "cannot call a waiting helper while holding a Willow lock",
            "Channel.recv",
        ],
    );
}

#[test]
fn lock_default_body_wait_is_rejected_through_a_concrete_receiver() {
    assert_compile_error_contains(
        r#"
interface Receiver extends Send {
    fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

class Impl implements Receiver {}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    let receiver = new Impl();
    lock m as value {
        receiver.run(ch);
    }
}
"#,
        &[
            "error[E2604]",
            "cannot call a waiting helper while holding a Willow lock",
            "Channel.recv",
        ],
    );
}

/// Perspective 39: imported implementation capabilities preserve the waiting
/// operation's source witness, so interface dispatch rejects its actual body.
/// Unavailable-unit fail-closed behavior is covered by the effect-query tests.
#[test]
fn lock_lower_39_imported_interface_implementation_reports_waiting_body() {
    let project = TestProject::new(
        "lock_interface_effect_import",
        &[
            (
                "receiver.wi",
                r#"
pub interface Receiver extends Send {
    fn run(self);
}

pub class Impl implements Receiver {
    pub channel: Channel<i64>;

    pub fn run(self) {
        let value = self.channel.recv();
    }
}
"#,
            ),
            (
                "main.wi",
                r#"
import receiver;

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    let target: receiver::Receiver = new receiver::Impl(ch);
    lock m as value {
        target.run();
    }
}
"#,
            ),
        ],
    );
    let output = project.compile("main.wi");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "unexpectedly compiled: {stderr}");
    assert!(stderr.contains("error[E2604]"), "{stderr}");
    assert!(
        stderr.contains("Channel.recv") && stderr.contains("receiver.wi"),
        "{stderr}"
    );
}

/// Perspective 40: a default body's effect belongs only to implementations
/// that actually inherit it. If every reachable implementation overrides the
/// method with a pure body, interface dispatch remains legal under the lock.
#[test]
fn lock_lower_40_unused_waiting_default_does_not_taint_override() {
    let (out, ok) = compile_and_run(
        r#"
interface Receiver extends Send {
    fn run(self, ch: &mut Channel<i64>) -> i64 {
        return ch.recv();
    }
}

class Impl implements Receiver {
    pub fn run(self, ch: &mut Channel<i64>) -> i64 {
        return 7;
    }
}

fn main() {
    let m = Mutex::new(0);
    let mut ch: Channel<i64> = Channel::new();
    let receiver: Receiver = new Impl();
    let mut result=0;
    lock m as value {
        result=receiver.run(&mut ch);
    }
    println(result);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

/// Perspective 41: a class receiver's declared type only bounds the dynamic
/// type from above, so E2604 must consider the whole override union. This
/// program compiled clean before shared call-graph analysis: `Base::run` is pure, and the
/// waiting body lives in a subclass the call site never names.
#[test]
fn lock_lower_41_subclass_override_wait_is_rejected_through_a_base_receiver() {
    assert_compile_error_contains(
        r#"
open class Base {
    pub open fn run(self, ch: Channel<i64>) {}
}

class Derived extends Base {
    pub override fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    let base: Base = new Derived();
    lock m as value {
        base.run(ch);
    }
}
"#,
        &[
            "error[E2604]",
            "cannot call a waiting helper while holding a Willow lock",
            "Derived::run",
        ],
    );
}

/// Perspective 42: the union is bounded below by the declared type, so it is
/// not a blanket taint. Naming the pure sibling keeps the call legal and the
/// program still runs — the widening cannot be "report every class that
/// declares the name".
#[test]
fn lock_lower_42_pure_sibling_receiver_stays_legal() {
    let (out, ok) = compile_and_run(
        r#"
open class Base {
    pub open fn run(self, ch: &mut Channel<i64>) -> i64 {0}
}

class Quiet extends Base {
    pub override fn run(self, ch: &mut Channel<i64>) -> i64 {
        return 7;
    }
}

class Loud extends Base {
    pub override fn run(self, ch: &mut Channel<i64>) -> i64 {
        return ch.recv();
    }
}

fn main() {
    let m = Mutex::new(0);
    let mut ch: Channel<i64> = Channel::new();
    let quiet = new Quiet();
    let mut result=0;
    lock m as value {
        result=quiet.run(&mut ch);
    }
    println(result);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

/// Perspective 43: one call site is one diagnostic. The union records an edge
/// per member, and three waiting overrides must not become three errors on the
/// same span.
#[test]
fn lock_lower_43_override_union_reports_one_diagnostic_per_callsite() {
    let stderr = compile_error_stderr(
        r#"
open class Base {
    pub open fn run(self, ch: Channel<i64>) {}
}

class One extends Base {
    pub override fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

class Two extends Base {
    pub override fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

class Three extends Base {
    pub override fn run(self, ch: Channel<i64>) {
        let value = ch.recv();
    }
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    let base: Base = new One();
    lock m as value {
        base.run(ch);
    }
}
"#,
    );
    assert_eq!(
        stderr.matches("error[E2604]").count(),
        1,
        "expected one E2604, got: {stderr}"
    );
}

/// Perspective 44: an `async` callee is an edge in the shared
/// graph, but a masked one. Calling one eagerly creates a Task; the waiting
/// happens on the Task, not on the caller's stack, so a helper that only spawns
/// stays wait-free and remains legal inside a critical section.
#[test]
fn lock_lower_44_eager_async_call_does_not_transmit_the_wait() {
    let (out, ok) = compile_and_run(
        r#"
fn waiter(ch: &mut Channel<i64>) -> i64 {
    return ch.recv();
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    ch.send(4);
    lock m as mut value {
        // Eager: a Task is created here, nothing waits here.
        let _pending = spawn (|| { let mut local_channel0 = ch; waiter(&mut local_channel0) })();
        value = value + 1;
    }
    println(1);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

/// Perspective 45: awaiting the same callee inside the section is still
/// rejected. The mask suppresses the effect across the *call* edge only; the
/// `await` is a direct suspension of this body.
#[test]
fn lock_lower_45_awaiting_inside_the_section_is_still_rejected() {
    assert_compile_error_contains(
        r#"
fn waiter(ch: Channel<i64>) -> i64 {
    return ch.recv();
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    lock m as mut value {
        value = waiter(ch);
    }
}
"#,
        &["error[E2604]"],
    );
}

/// Perspective 46: the mask is one hop deep, not transitive laundering. A
/// *synchronous* helper that itself waits still taints its caller, even when a
/// sibling async callee in the same body is masked.
#[test]
fn lock_lower_46_a_sync_waiting_helper_still_taints_through_a_masked_sibling() {
    assert_compile_error_contains(
        r#"
fn spawned(ch: &mut Channel<i64>) -> i64 {
    return ch.recv();
}

fn blocking(ch: Channel<i64>) -> i64 {
    return ch.recv();
}

fn mixed(ch: Channel<i64>) -> i64 {
    let _pending = spawn (|| { let mut local_channel0 = ch; spawned(&mut local_channel0) })();
    return blocking(ch);
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    lock m as mut value {
        value = mixed(ch);
    }
}
"#,
        &["error[E2604]", "mixed"],
    );
}

/// Perspective 47: a purely recursive synchronous cycle carries no wait seed,
/// so the shared fixpoint must still prove it wait-free rather than giving up
/// on the cycle. Recursion alone is not a wait.
///
/// The program is still rejected, by E0810, because an unpreemptible sync
/// helper cannot run in task context — and that is the point: the two analyses
/// now share one fixpoint and must still reach *different* conclusions about
/// the same cycle.
#[cfg(not(any(
    all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_env = "msvc", target_arch = "x86_64")
)))]
#[test]
fn lock_lower_47_a_pure_recursive_cycle_is_still_provably_wait_free() {
    let stderr = compile_error_stderr(
        r#"
fn even(n: i64) -> bool {
    if n == 0 {
        return true;
    }
    return odd(n - 1);
}

fn odd(n: i64) -> bool {
    if n == 0 {
        return false;
    }
    return even(n - 1);
}

fn main() {
    let m = Mutex::new(0);
    lock m as mut value {
        if even(6) {
            value = value + 1;
        }
    }
}
"#,
    );
    assert!(stderr.contains("error[E0810]"), "{stderr}");
    assert!(
        !stderr.contains("error[E2604]"),
        "the cycle has no wait seed, so it must not be reported as waiting: {stderr}"
    );
}

/// Perspective 48: a recursive cycle that *does* reach a wait taints every
/// member, so entering the cycle from either end is rejected. The fixpoint has
/// to keep iterating a cycle rather than settling on first visit.
#[test]
fn lock_lower_48_a_waiting_recursive_cycle_taints_every_member() {
    assert_compile_error_contains(
        r#"
fn even(n: i64, ch: Channel<i64>) -> bool {
    if n == 0 {
        let value = ch.recv();
        return true;
    }
    return odd(n - 1, ch);
}

fn odd(n: i64, ch: Channel<i64>) -> bool {
    if n == 0 {
        return false;
    }
    return even(n - 1, ch);
}

fn main() {
    let m = Mutex::new(0);
    let ch: Channel<i64> = Channel::new();
    lock m as mut value {
        if odd(6, ch) {
            value = value + 1;
        }
    }
}
"#,
        &["error[E2604]"],
    );
}

/// Perspective 49: E0810 still fires for a recursive synchronous helper called
/// from task context, and still names recursion rather than a loop. The witness
/// is the `min` of the reasons, and `Loop` sorting first must not turn a purely
/// recursive helper into a phantom `while`.
#[test]
fn lock_lower_49_recursion_witness_survives_the_shared_fixpoint() {
    assert_sync_preemption_capability(
        r#"
fn fib(n: i64) -> i64 {
    if n <= 1 {
        return n;
    }
    return fib(n - 1) + fib(n - 2);
}

fn main() {
    println(fib(10));
}
"#,
        &["error[E0810]", "unbounded recursive work"],
    );
}

/// Perspective 50: a helper that both loops and reaches recursion is reported
/// as looping. `Loop` sorts before `Recursion`, and the shared witness join is
/// `min`, which is what preserves the long-standing wording.
#[test]
fn lock_lower_50_loop_dominates_recursion_in_the_witness_join() {
    assert_sync_preemption_capability(
        r#"
fn spin(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    return spin(n - 1);
}

fn drive(n: i64) -> i64 {
    let mut total = 0;
    let mut i = 0;
    while i < n {
        total = total + spin(i);
        i = i + 1;
    }
    return total;
}

fn main() {
    println(drive(3));
}
"#,
        &["error[E0810]", "with a loop is not preemptible"],
    );
}

#[test]
fn rwlock_lower_01_writers_preserve_all_updates() {
    let (out, ok) = compile_and_run(RWLOCK_CONTENDED_COUNTER_SRC);
    assert!(ok, "{out}");
    assert_eq!(out, "1000\n");
}

#[test]
fn rwlock_lower_02_one_worker_waits_without_blocking_it() {
    let (out, ok) = compile_and_run_with_env(
        RWLOCK_CONTENDED_COUNTER_SRC,
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "1")],
    );
    assert!(ok, "single-worker RwLock contention must progress: {out}");
    assert_eq!(out, "1000\n");
}

#[test]
fn rwlock_lower_03_sixteen_workers_keep_exclusive_writes_exact() {
    let (out, ok) = compile_and_run_with_env(
        RWLOCK_CONTENDED_COUNTER_SRC,
        &[("WILLOW_WORKERS", "16"), ("WILLOW_TASK_BUDGET", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1000\n");
}

#[test]
fn rwlock_lower_04_reference_commit_survives_gc_stress() {
    let source = r#"
fn main() {
    let r = RwLock::new("");
    lock write r as mut value { value = "wil" + "low"; }
    gc_collect();
    lock read r as value { println(value); }
}
"#;
    let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_GC_STRESS", "1")]);
    assert!(ok, "{out}");
    assert_eq!(out, "willow\n");
}

#[test]
fn rwlock_lower_05_early_return_releases_reader_and_writer() {
    let (out, ok) = compile_and_run(
        r#"
fn set(r: RwLock<i64>) -> i64 {
    lock write r as mut value { value = 9; return value; }
}
fn get(r: RwLock<i64>) -> i64 {
    lock read r as value { return value; }
}
fn main() {
    let r = RwLock::new(1);
    println(set(r));
    println(get(r));
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "9\n9\n");
}

#[test]
fn rwlock_lower_06_read_binding_is_immutable() {
    assert_compile_error_contains(
        "fn main() { let r = RwLock::new(0); lock read r as value { value = 1; } }",
        &["error[E0301]", "immutable"],
    );
}

#[test]
fn rwlock_lower_07_accessors_are_replaced_atomically() {
    for method in ["read()", "write(1)"] {
        assert_compile_error_contains(
            &format!("fn main() {{ let r = RwLock::new(0); r.{method}; }}"),
            &["lock read", "lock write", "BlockingRwCell<T>"],
        );
    }
}

#[test]
fn rwlock_lower_08_blocking_compatibility_type_is_explicit() {
    let (out, ok) = compile_and_run(
        "fn main() { let r = BlockingRwCell::new(1); r.write(2); println(r.read()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn rwlock_lower_09_multiple_reader_tasks_complete() {
    let (out, ok) = compile_and_run_with_env(
        r#"
fn read(r: RwLock<i64>) -> i64 {
    lock read r as value { return value; }
}
fn main() {
    let r = RwLock::new(7);
    let a = spawn read(r); let b = spawn read(r); let c = spawn read(r); let d = spawn read(r);
    println(a.join() + b.join() + c.join() + d.join());
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "28\n");
}

#[test]
fn rwlock_lower_10_one_worker_progresses_unrelated_task_while_waiter_is_parked() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn hold(r: &mut RwLock<i64>, entered: &mut AtomicI64, progressed: &mut AtomicI64) {
    lock write r as mut value {
        entered.store(1);
        while progressed.load() == 0 {}
        value = 9;
    }
}
fn wait_for_read(r: RwLock<i64>, entered: &mut AtomicI64, ready: &mut Channel<i64>) -> i64 {
    while entered.load() == 0 { yield(); }
    ready.send(test_current_task());
    lock read r as value { return value; }
}
fn unrelated(ready: &mut Channel<i64>, progressed: &mut AtomicI64) {
    let waiter = ready.recv();
    while !test_task_parked(waiter) { yield(); }
    progressed.store(1);
}
fn main() {
    let r = RwLock::new(0);
    let entered = AtomicI64::new(0);
    let progressed = AtomicI64::new(0);
    let ready = Channel<i64>::new();
    let owner = (match r { captured_argument0 => match entered { captured_argument1 => match progressed { captured_argument2 => spawn (|| { let mut local_lock=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; hold(&mut local_lock, &mut local_channel1, &mut local_channel2) })() } } });
    let waiter = (match r { captured_argument0 => match entered { captured_argument1 => match ready { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; wait_for_read(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } });
    let bystander = (match ready { captured_argument0 => match progressed { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; unrelated(&mut local_channel0, &mut local_channel1) })() } });
    owner.join();
    bystander.join();
    println(progressed.load());
    println(waiter.join());
}
"#,
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n9\n");
}

#[test]
fn lock_gc_handle_01_mutex_constructor_roots_reference_argument() {
    let (out, ok) = compile_and_run_with_env(
        r#"
class Node { pub value: i64; }
fn main() {
    let m = Mutex::new(new Node(7));
    gc_collect();
    lock m as node { println(node.value); }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn lock_gc_handle_02_rwlock_constructor_and_trace_update_reference() {
    let (out, ok) = compile_and_run_with_env(
        r#"
class Node { pub value: i64; }
fn main() {
    let r = RwLock::new(new Node(8));
    gc_collect();
    lock read r as node { println(node.value); }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn lock_gc_handle_03_mutex_constructor_remembers_young_value_through_holder() {
    let (out, ok) = compile_and_run_with_env(
        r#"
class Payload { pub tag: i64; }
class Holder { pub lock: Mutex<Payload>; }

fn main() {
    // Runtime lock handles are old-generation objects. Keep this handle reachable
    // only through another object so a direct stack root cannot mask a missing
    // old-to-young remembered-set edge for its initial protected value.
    let holder = new Holder(Mutex::new(new Payload(1234567)));
    gc_minor_collect();

    let mut i = 0;
    while i < 4096 {
        let junk = new Payload(-1);
        i = i + 1;
    }

    lock holder.lock as value { println(value.tag); }
}
"#,
        &[("WILLOW_GC_VERIFY_BARRIER", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1234567\n");
}

#[test]
fn lock_gc_handle_04_rwlock_constructor_remembers_young_value_through_holder() {
    let (out, ok) = compile_and_run_with_env(
        r#"
class Payload { pub tag: i64; }
class Holder { pub lock: RwLock<Payload>; }

fn main() {
    // Deliberately do not enable WILLOW_GC_STRESS=alloc: stress allocation sends
    // the payload directly to old generation and makes this edge vacuous.
    let holder = new Holder(RwLock::new(new Payload(7654321)));
    gc_minor_collect();

    let mut i = 0;
    while i < 4096 {
        let junk = new Payload(-1);
        i = i + 1;
    }

    lock read holder.lock as value { println(value.tag); }
}
"#,
        &[("WILLOW_GC_VERIFY_BARRIER", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7654321\n");
}

#[test]
fn lock_gc_handle_05_waiting_and_owned_frames_root_rwlock_during_collection() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
class Node { pub value: i64; }
fn hold(r: &mut RwLock<Node>, started: &mut AtomicI64, collected: &mut AtomicBool) {
    lock write r as mut node {
        started.store(1);
        while !collected.load() {}
        node = new Node(node.value + 1);
    }
}
fn wait_read(r: RwLock<Node>, started: &mut AtomicI64, ready: &mut Channel<i64>) -> i64 {
    // Spawn order does not guarantee acquisition order. Wait until the writer
    // owns the lock so this read must observe its update after release.
    while started.load() == 0 { yield(); }
    ready.send(test_current_task());
    lock read r as node { return node.value; }
}
fn collect_when_held(ready: &mut Channel<i64>, collected: &mut AtomicBool) {
    let waiter = ready.recv();
    while !test_task_parked(waiter) { yield(); }
    gc_collect();
    collected.store(true);
}
fn main() {
    let r = RwLock::new(new Node(10));
    let started = AtomicI64::new(0);
    let ready = Channel<i64>::new();
    let collected = AtomicBool::new(false);
    let owner = (match r { captured_argument0 => match started { captured_argument1 => match collected { captured_argument2 => spawn (|| { let mut local_lock=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; hold(&mut local_lock, &mut local_channel1, &mut local_channel2) })() } } });
    let waiter = (match r { captured_argument0 => match started { captured_argument1 => match ready { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; wait_read(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } });
    let collector = (match ready { captured_argument0 => match collected { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; collect_when_held(&mut local_channel0, &mut local_channel1) })() } });
    owner.join();
    collector.join();
    println(waiter.join());
}
"#,
        &[
            ("WILLOW_WORKERS", "1"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "alloc"),
            ("WILLOW_GC_VERIFY_BARRIER", "1"),
        ],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "11\n");
}

#[test]
fn async_reference_escape_reports_e1708() {
    let (ok, diagnostics) = compile_with_compiler_env(
        "fn read(x: &i64) -> i64 { return x; } fn main() { let x = 1; let _task = spawn read(&x); }",
        &[],
    );
    assert!(!ok, "escaping task borrow unexpectedly compiled");
    assert!(!diagnostics.contains("error[E1707]"), "{diagnostics}");
    assert!(diagnostics.contains("error[E1708]"), "{diagnostics}");
    assert!(
        diagnostics.contains("task reference borrow escapes its discharge block"),
        "{diagnostics}"
    );
}

#[test]
fn imported_synchronous_reference_call_returns_independent_task() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "factory.wi",
                "fn other() -> i64 { return 42; } pub fn make(x: &i64) -> Task<i64> { return spawn other(); }",
            ),
            (
                "main.wi",
                "import factory; fn consume(task: Task<i64>) -> Task<i64> { return task; } fn main() { let x = 1; let task = factory::make(&x); println(consume(task).join()); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn imported_asynchronous_reference_call_still_rejects_escape() {
    let project = TestProject::new(
        "imported_async_reference_escape",
        &[
            ("factory.wi", "pub fn make(x: &i64) -> i64 { return x; }"),
            (
                "main.wi",
                "import factory; fn consume(task: Task<i64>) {} fn main() { let x = 1; let task = spawn factory::make(&x); consume(task); }",
            ),
        ],
    );
    let output = project.compile("main.wi");
    assert!(!output.status.success());
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostics.contains("error[E1708]"), "{diagnostics}");
}

/// Cross-unit lock effects: direct, transitive, method/default and eager async.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the cross-module callable matrix keeps source fixtures and expected lock-effect rejection together under one compilation and witness-checking harness"
)]
fn lock_imported_callable_effects() {
    let cases = [
        (
            "free wait",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "free pure",
            "pub fn run(ch: Channel<i64>) {}",
            "import worker;",
            "worker::run(ch);",
            false,
        ),
        (
            "free async",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker;",
            "let task = spawn worker::run(ch);",
            false,
        ),
        (
            "async awaited",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "alias wait",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker as renamed;",
            "renamed::run(ch);",
            true,
        ),
        (
            "item wait",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker::run;",
            "run(ch);",
            true,
        ),
        (
            "item async",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker::run;",
            "let task = spawn run(ch);",
            false,
        ),
        (
            "item pure",
            "pub fn run(ch: Channel<i64>) {}",
            "import worker::run;",
            "run(ch);",
            false,
        ),
        (
            "method wait",
            "pub class Runner { pub fn run(self, ch: Channel<i64>) { ch.recv(); } }",
            "import worker;",
            "let runner = new worker::Runner(); runner.run(ch);",
            true,
        ),
        (
            "method pure",
            "pub class Runner { pub fn run(self, ch: Channel<i64>) {} }",
            "import worker;",
            "let runner = new worker::Runner(); runner.run(ch);",
            false,
        ),
        (
            "method async",
            "pub class Runner { pub fn run(self, ch: Channel<i64>) { ch.recv(); } }",
            "import worker;",
            "let runner = new worker::Runner(); let task = spawn runner.run(ch);",
            false,
        ),
        (
            "transitive",
            "fn wait(ch: Channel<i64>) { ch.recv(); } pub fn run(ch: Channel<i64>) { wait(ch); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "sync spawn",
            "fn wait(ch: Channel<i64>) { ch.recv(); } pub fn run(ch: Channel<i64>) { let _task = spawn wait(ch); }",
            "import worker;",
            "worker::run(ch);",
            false,
        ),
        (
            "local wrapper",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker; fn wrapper(ch: Channel<i64>) { worker::run(ch); }",
            "wrapper(ch);",
            true,
        ),
        (
            "local spawn wrapper",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker; fn wrapper(ch: Channel<i64>) { let task = spawn worker::run(ch); }",
            "wrapper(ch);",
            false,
        ),
        (
            "default local impl",
            "pub interface Receiver extends Send { fn run(self, ch: Channel<i64>) { ch.recv(); } }",
            "import worker; class Runner implements worker::Receiver {}",
            "let runner = new Runner(); runner.run(ch);",
            true,
        ),
        (
            "default imported impl",
            "pub interface Receiver extends Send { fn run(self, ch: Channel<i64>) { ch.recv(); } } pub class Runner implements Receiver {}",
            "import worker;",
            "let runner = new worker::Runner(); runner.run(ch);",
            true,
        ),
        (
            "pure default",
            "pub interface Receiver extends Send { fn run(self, ch: Channel<i64>) {} } pub class Runner implements Receiver {}",
            "import worker;",
            "let runner = new worker::Runner(); runner.run(ch);",
            false,
        ),
        (
            "override pure",
            "pub interface Receiver extends Send { fn run(self, ch: Channel<i64>) { ch.recv(); } } pub class Runner implements Receiver { pub fn run(self, ch: Channel<i64>) {} }",
            "import worker;",
            "let runner = new worker::Runner(); runner.run(ch);",
            false,
        ),
        (
            "send wait",
            "pub fn run(ch: Channel<i64>) { ch.send(1); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "read lock",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "write lock",
            "pub fn run(ch: Channel<i64>) { ch.recv(); }",
            "import worker;",
            "worker::run(ch);",
            true,
        ),
        (
            "static wait",
            "pub class Runner { pub static fn run(ch: Channel<i64>) { ch.recv(); } }",
            "import worker;",
            "worker::Runner::run(ch);",
            true,
        ),
        (
            "static pure",
            "pub class Runner { pub static fn run(ch: Channel<i64>) {} }",
            "import worker;",
            "worker::Runner::run(ch);",
            false,
        ),
        (
            "constructor wait",
            "pub class Runner { pub init(self, ch: Channel<i64>) { ch.recv(); } }",
            "import worker;",
            "let runner = new worker::Runner(ch);",
            true,
        ),
        (
            "constructor pure",
            "pub class Runner { pub init(self) {} }",
            "import worker;",
            "let runner = new worker::Runner();",
            false,
        ),
    ];
    for (name, worker, imports, call, rejected) in cases {
        let (mutex, lock) = match name {
            "read lock" => ("RwLock", "lock read"),
            "write lock" => ("RwLock", "lock write"),
            _ => ("Mutex", "lock"),
        };
        let main = format!(
            "{imports} fn main() {{ let m = {mutex}::new(0); let ch: Channel<i64> = Channel::new(); {lock} m as value {{ {call} }} }}"
        );
        let project = TestProject::new(
            "lock_imported_effect",
            &[("worker.wi", worker), ("main.wi", &main)],
        );
        let output = project.compile("main.wi");
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            diagnostics.contains("error[E2604]"),
            rejected,
            "{name}: {diagnostics}"
        );
        if !rejected {
            assert!(output.status.success(), "{name}: {diagnostics}");
        }
        if name == "free wait" {
            assert!(
                diagnostics.contains("worker.wi") && diagnostics.contains("recv"),
                "missing declaring-unit witness: {diagnostics}"
            );
        }
    }
}

#[test]
fn lock_imported_default_from_third_module() {
    let project = TestProject::new(
        "lock_imported_default_three_units",
        &[
            (
                "proto.wi",
                "pub interface Receiver extends Send { fn run(self, ch: Channel<i64>) { ch.recv(); } }",
            ),
            (
                "impls.wi",
                "import proto; pub class Runner implements proto::Receiver {}",
            ),
            (
                "main.wi",
                "import impls; fn main() { let m = Mutex::new(0); let ch: Channel<i64> = Channel::new(); let runner = new impls::Runner(); lock m as value { runner.run(ch); } }",
            ),
        ],
    );
    let output = project.compile("main.wi");
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostics.contains("error[E2604]"), "{diagnostics}");
}

#[test]
fn stable_borrowed_scalars_example() {
    let source = include_str!("../../../tests/regressions/stable_borrowed_scalars.wi");
    for env in [
        vec![("WILLOW_WORKERS", "1")],
        vec![("WILLOW_WORKERS", "2"), ("WILLOW_GC_STRESS", "alloc")],
    ] {
        let (out, ok) = compile_and_run_with_env(source, &env);
        assert!(ok, "{out}");
        assert_eq!(out, "42\n4.25\ntrue\n");
    }
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "42\n4.25\ntrue\n");
}

#[test]
fn lock_project_local_method_identity() {
    let project = TestProject::new(
        "lock_project_local_identity",
        &[
            (
                "project.toml",
                "[project]\nname=\"lock-evidence\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n",
            ),
            (
                "src/sheet.wi",
                "pub class Sheet { pub n: i64; pub fn set(self, id: i64) -> i64 { if !self.ok(id) { return 0; } return id; } pub fn ok(self, id: i64) -> bool { return id >= 0; } }",
            ),
            (
                "src/main.wi",
                "import sheet::Sheet; fn main() { let doc = Mutex::new(new Sheet(0)); lock doc as s { println(s.set(1)); } }",
            ),
        ],
    );
    let output = project.package_command("check");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = project.package_command("build");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = project.run();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
}

/// Ten call shapes, each checked both with a pure leaf and a blocking leaf.
#[test]
fn lock_project_method_evidence_matrix() {
    let shapes = [
        (
            "self",
            "",
            "pub fn run(self) -> i64 { return self.leaf(); }",
        ),
        (
            "chain",
            "",
            "pub fn run(self) -> i64 { return self.mid(); } pub fn mid(self) -> i64 { return self.leaf(); }",
        ),
        (
            "recursive",
            "",
            "pub fn run(self) -> i64 { return self.recur(0); } pub fn recur(self, n: i64) -> i64 { if n > 0 { return self.recur(n - 1); } return self.leaf(); }",
        ),
        (
            "mutual",
            "",
            "pub fn run(self) -> i64 { return self.a(0); } pub fn a(self, n: i64) -> i64 { if n > 0 { return self.b(n - 1); } return self.leaf(); } pub fn b(self, n: i64) -> i64 { return self.a(n); }",
        ),
        (
            "static",
            "",
            "pub fn run(self) -> i64 { return C::helper(self); } pub static fn helper(c: C) -> i64 { return c.leaf(); }",
        ),
        (
            "free",
            "pub fn helper(c: C) -> i64 { return c.leaf(); }",
            "pub fn run(self) -> i64 { return helper(self); }",
        ),
        (
            "branch",
            "",
            "pub fn run(self) -> i64 { if self.leaf() > 0 { return self.leaf(); } return 0; }",
        ),
        (
            "loop",
            "",
            "pub fn run(self) -> i64 { let mut n = 0; for i in 0..2 { n = self.leaf(); } return n; }",
        ),
        (
            "interface",
            "pub interface I extends Send { fn run(self) -> i64; }",
            "pub fn run(self) -> i64 { return self.leaf(); }",
        ),
        (
            "default",
            "pub interface I extends Send { fn leaf(self) -> i64; fn run(self) -> i64 { return self.leaf(); } }",
            "",
        ),
    ];
    for (shape, prefix, methods) in shapes {
        for blocking in [false, true] {
            let implements = if matches!(shape, "interface" | "default") {
                " implements I"
            } else {
                ""
            };
            let leaf = if blocking {
                "let value = self.ch.recv(); return 7;"
            } else {
                "return 7;"
            };
            let provider = format!(
                "{prefix} pub class C{implements} {{ pub ch: Channel<i64>; pub fn leaf(self) -> i64 {{ {leaf} }} {methods} }}"
            );
            let receiver = if matches!(shape, "interface" | "default") {
                "let c: provider::I = new provider::C(ch);"
            } else {
                "let c = new provider::C(ch);"
            };
            let main = format!(
                "import provider; fn main() {{ let ch: Channel<i64> = Channel::new(); {receiver} let m = Mutex::new(0); lock m as n {{ println(c.run()); }} }}"
            );
            let project = TestProject::new(
                "lock_project_evidence",
                &[
                    (
                        "project.toml",
                        "[project]\nname=\"lock-evidence\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n",
                    ),
                    ("src/provider.wi", &provider),
                    ("src/main.wi", &main),
                ],
            );
            let output = project.package_command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            if blocking {
                assert!(
                    !output.status.success() && stderr.contains("E2604"),
                    "{shape}: {stderr}"
                );
                assert!(stderr.contains("Channel.recv"), "{shape}: {stderr}");
            } else {
                assert!(output.status.success(), "{shape}: {stderr}");
                let output = project.package_command("build");
                assert!(
                    output.status.success(),
                    "{shape}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let output = project.run();
                assert!(
                    output.status.success(),
                    "{shape}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    "7",
                    "{shape}"
                );
            }
        }
    }
}

#[test]
fn lock_project_inherited_interface_evidence() {
    for blocking in [false, true] {
        let leaf = if blocking {
            "let value = self.ch.recv(); return 9;"
        } else {
            "return 9;"
        };
        let provider = format!(
            "pub interface I extends Send {{ fn run(self) -> i64; }} pub open class Base implements I {{ pub ch: Channel<i64>; pub fn run(self) -> i64 {{ return self.leaf(); }} pub open fn leaf(self) -> i64 {{ return 0; }} }} pub class Child extends Base {{ pub override fn leaf(self) -> i64 {{ {leaf} }} }}"
        );
        for (import, receiver) in [
            ("import provider;", "provider::Child"),
            ("import provider::Child as Selected;", "Selected"),
        ] {
            let main = format!(
                "{import} fn main() {{ let ch: Channel<i64> = Channel::new(); let c = new {receiver}(ch); let m = Mutex::new(0); lock m as n {{ println(c.run()); }} }}"
            );
            let project = TestProject::new(
                "lock_project_inherited",
                &[
                    (
                        "project.toml",
                        "[project]\nname=\"lock-evidence\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n",
                    ),
                    ("src/provider.wi", &provider),
                    ("src/main.wi", &main),
                ],
            );
            let output = project.package_command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            if blocking {
                assert!(
                    !output.status.success()
                        && stderr.contains("E2604")
                        && stderr.contains("Channel.recv"),
                    "{stderr}"
                );
            } else {
                assert!(output.status.success(), "{stderr}");
                let output = project.package_command("build");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let output = project.run();
                assert!(output.status.success());
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "9");
            }
        }
    }
}

#[test]
fn lock_project_super_constructor_evidence() {
    for blocking in [false, true] {
        let wait = if blocking {
            "let value = ch.recv();"
        } else {
            ""
        };
        let provider = format!(
            "pub open class Base {{ pub n: i64; pub init(self, ch: Channel<i64>) {{ self.n = 8; {wait} }} }} pub class Child extends Base {{ pub init(self, ch: Channel<i64>) {{ super.init(ch); }} pub fn get(self) -> i64 {{ return self.n; }} }} pub fn build(ch: Channel<i64>) -> i64 {{ return new Child(ch).get(); }}"
        );
        let project = TestProject::new(
            "lock_project_super",
            &[
                (
                    "project.toml",
                    "[project]\nname='lock-super'\nversion='0.1.0'\n[willow]\nmanifest-version=1\n",
                ),
                ("src/provider.wi", &provider),
                (
                    "src/main.wi",
                    "import provider; fn main() { let ch: Channel<i64> = Channel::new(); let m = Mutex::new(0); lock m as n { println(provider::build(ch)); } }",
                ),
            ],
        );
        let output = project.package_command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if blocking {
            assert!(
                !output.status.success()
                    && stderr.contains("E2604")
                    && stderr.contains("Channel.recv"),
                "{stderr}"
            );
        } else {
            assert!(output.status.success(), "{stderr}");
            let output = project.package_command("build");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = project.run();
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "8");
        }
    }
}
