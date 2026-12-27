use super::*;

// ----------------------------------------------------------------------------
// Cooperative task await (willow: async work migrated off one-OS-thread-per
// task onto the cooperative scheduler). `spawn f(args)` queues a
// lightweight task; `await` suspends until its target completes.
// ----------------------------------------------------------------------------

// Await returns each task's result, regardless of await order.
#[test]
fn coop_spawn_01_await_order_independent() {
    let (out, ok) = compile_and_run(
        r#"
fn sq(x: i64) -> i64 { return x * x; }
fn main() {
    let a = spawn sq(2);
    let b = spawn sq(3);
    let c = spawn sq(4);
    println(c.join());
    println(a.join());
    println(b.join());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "16\n4\n9\n");
}

// Many lightweight tasks: spawning a lot is cheap (no OS thread per spawn).
#[test]
fn coop_spawn_02_many_tasks() {
    let (out, ok) = compile_and_run(
        r#"
fn id(x: i64) -> i64 { return x; }
fn main() {
    let a = spawn id(1);
    let b = spawn id(2);
    let c = spawn id(3);
    let d = spawn id(4);
    let e = spawn id(5);
    let f = spawn id(6);
    let g = spawn id(7);
    let h = spawn id(8);
    let total = a.join() + b.join() + c.join() + d.join()
        + e.join() + f.join() + g.join() + h.join();
    println(total);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "36\n");
}

// A spawned producer is driven by the consumer's `recv()` (cooperative, no
// cross-thread deadlock).
#[test]
fn coop_spawn_03_channel_producer_consumer() {
    let (out, ok) = compile_and_run(
        r#"
fn producer(ch: &mut Channel<i64>) {
    ch.send(1);
    ch.send(2);
    ch.send(3);
    ch.close();
}
fn main() {
    let ch = Channel<i64>::new();
    let h = spawn (|| { let mut local_channel0 = ch; producer(&mut local_channel0) })();
    println(ch.recv());
    println(ch.recv());
    println(ch.recv());
    h.join();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n3\n");
}

// Task with GC-managed args (object + string), result read via await, under
// GC stress: the frame roots the args and traces the result slot.
#[test]
fn coop_spawn_04_gc_args_and_result() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
class Box { v: i64; pub static fn new(v: i64) -> Box { return new Box(v); } pub fn get(self) -> i64 { return self.v; } }
fn label(b: Box, name: String) -> String {
    return name;
}
fn value(b: Box) -> i64 {
    return b.get();
}
fn main() {
    let b = Box::new(7);
    let h1 = spawn label(b, "tag");
    let h2 = spawn value(b);
    println(h1.join());
    println(h2.join());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "tag\n7\n");
}

// A non-i64 (bool) spawn result round-trips through the frame result slot.
#[test]
fn coop_spawn_05_bool_result() {
    let (out, ok) = compile_and_run(
        r#"
fn positive(x: i64) -> bool { return x > 0; }
fn main() {
    let a = spawn positive(5);
    let b = spawn positive(-5);
    println(a.join());
    println(b.join());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\nfalse\n");
}

// Slice 5: awaits inside if/else and while are lowered by the CFG-based
// cooperative state machine.
#[test]
fn coop_async_09_await_in_if_else_both_return() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn pick(flag: bool) -> i64 {
    if flag {
        sleep(1);
        return 10;
    } else {
        sleep(1);
        sleep(1);
        return 20;
    }
}
fn main() {
    println(pick(true));
    println(pick(false));
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "10\n20\n");
}

#[test]
fn coop_async_10_await_in_if_else_merge() {
    // Both arms fall through to a shared CFG merge, carrying a frame-backed local.
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn run(flag: bool) -> i64 {
    let mut r = 0;
    if flag {
        sleep(1);
        r = 10;
    } else {
        sleep(1);
        r = 20;
    }
    sleep(1);
    return r + 1;
}
fn main() {
    println(run(true));
    println(run(false));
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "11\n21\n");
}

#[test]
fn coop_async_11_await_in_while() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn sum(n: i64) -> i64 {
    let mut total = 0;
    let mut i = 0;
    while i < n {
        sleep(1);
        total = total + i;
        i = i + 1;
    }
    return total;
}
fn main() { println(sum(4)); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "6\n");
}

#[test]
fn coop_async_12_await_in_if_inside_while() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn run(n: i64) -> i64 {
    let mut total = 0;
    let mut i = 0;
    while i < n {
        if i == 1 {
            sleep(1);
            total = total + 100;
        } else {
            sleep(1);
            total = total + i;
        }
        i = i + 1;
    }
    return total;
}
fn main() { println(run(3)); }
"#,
    );
    assert!(ok, "{out}");
    // i=0: +0, i=1: +100, i=2: +2 => 102
    assert_eq!(out, "102\n");
}

#[test]
fn coop_async_13_gc_string_built_across_while_awaits() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn build(n: i64) -> String {
    let mut s = "";
    let mut i = 0;
    while i < n {
        sleep(1);
        s = s + "x";
        i = i + 1;
    }
    return s;
}
fn main() { println(build(3)); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "xxx\n");
}
