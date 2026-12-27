use super::*;

#[test]
fn channel_handle_cycle_survives_frame_stores_and_collection() {
    let source = include_str!("../../../example/channel_ownership_cycle.wi");
    let expected = format!("{}true\nabsent\n", "ping\n".repeat(8));
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_gc_stress(source),
        compile_and_run_gc_stress_mode(source, "minor"),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

// ----------------------------------------------------------------------------
// Cooperative channels: channel `recv` is a cooperative suspend
// point — an empty `recv` parks the consuming task as a channel waiter, and
// `send`/`close` wake it. This makes a recv-consumer a real cooperative task
// (task await works) and lets producer/consumer tasks interleave correctly.
// ----------------------------------------------------------------------------

// Producer and consumer tasks interleave; awaiting the consumer returns its result.
#[test]
fn coop_chan_01_task_producer_consumer() {
    let (out, ok) = compile_and_run(
        r#"
fn producer(ch: &mut Channel<i64>) -> i64 {
    let mut i = 1;
    while i <= 3 {
        sleep(1);
        ch.send(i * 10);
        i = i + 1;
    }
    ch.send(0);
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<i64>) -> i64 {
    let mut total = 0;
    let mut v = ch.recv();
    while v != 0 {
        println(v);
        total = total + v;
        v = ch.recv();
    }
    return total;
}
fn main() {
    let ch = Channel<i64>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0) })();
    let c = spawn (|| { let mut handle0=ch; consumer(&mut handle0) })();
    println(c.join());
    p.join();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "10\n20\n30\n60\n");
}

// Same, under GC stress (the channel value queue + frame slots survive).
#[test]
fn coop_chan_02_task_producer_consumer_gc() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn producer(ch: &mut Channel<i64>) -> i64 {
    let mut i = 1;
    while i <= 3 {
        sleep(1);
        ch.send(i);
        i = i + 1;
    }
    ch.send(0);
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<i64>) -> i64 {
    let mut total = 0;
    let mut v = ch.recv();
    while v != 0 {
        total = total + v;
        v = ch.recv();
    }
    return total;
}
fn main() {
    let ch = Channel<i64>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0) })();
    let c = spawn (|| { let mut handle0=ch; consumer(&mut handle0) })();
    println(c.join());
    p.join();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "6\n");
}

// A consumer that recvs in a `let` binding (first value) then loops with assign.
#[test]
fn coop_chan_03_recv_let_and_assign() {
    let (out, ok) = compile_and_run(
        r#"
fn producer(ch: &mut Channel<i64>) -> i64 {
    sleep(1);
    ch.send(7);
    ch.send(8);
    ch.close();
    return 0;
}
fn main() {
    let ch = Channel<i64>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0) })();
    let mut input=ch;
    let a = consume_first(&mut input);
    println(a);
    p.join();
}
fn consume_first(ch: &mut Channel<i64>) -> i64 {
    let x = ch.recv();
    let y = ch.recv();
    return x + y;
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "15\n");
}

// Channel<GC-type> buffers are GC-traced: computed (non-literal) string values
// queued in a channel survive collection until received (channel payload GC tracing).
#[test]
fn coop_chan_04_gc_element_channel_traced() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
fn producer(ch: &mut Channel<String>, tag: String) -> i64 {
    sleep(1);
    ch.send(tag + "-1");
    ch.send(tag + "-2");
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<String>) -> i64 {
    let a = ch.recv();
    let b = ch.recv();
    println(a);
    println(b);
    return 0;
}
fn main() {
    let ch = Channel<String>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0, "x") })();
    let c = spawn (|| { let mut handle0=ch; consumer(&mut handle0) })();
    c.join();
    p.join();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "x-1\nx-2\n");
}

#[test]
fn coop_chan_05_parked_receiver_frame_survives_gc_before_send() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn producer(ch: &mut Channel<String>, ready: &mut Channel<i64>) -> i64 {
    let consumer = ready.recv();
    while !test_task_parked(consumer) { yield(); }
    gc_collect();
    ch.send("done");
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<String>, prefix: String, ready: &mut Channel<i64>) -> String {
    let kept = prefix + "-keep";
    ready.send(test_current_task());
    let v = ch.recv();
    gc_collect();
    return kept + ":" + v;
}
fn main() {
    let ch = Channel<String>::new();
    let ready = Channel<i64>::new();
    let p = spawn (|| { let mut handle0=ch; let mut handle1=ready; producer(&mut handle0, &mut handle1) })();
    let c = spawn (|| { let mut handle0=ch; let mut handle2=ready; consumer(&mut handle0, "rx", &mut handle2) })();
    gc_collect();
    println(c.join());
    p.join();
}
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "rx-keep:done\n");
}

#[test]
fn coop_chan_06_gc_stress_all_scheduler_boundaries() {
    let (out, ok) = compile_and_run_gc_stress_all(
        r#"
class Box { pub text: String; }
fn producer(ch: &mut Channel<Box>) -> i64 {
    sleep(1);
    ch.send(new Box("v" + "1"));
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<Box>, prefix: String) -> String {
    let kept = prefix + "-keep";
    let b = ch.recv();
    return kept + ":" + b.text;
}
fn main() {
    let ch = Channel<Box>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0) })();
    let c = spawn (|| { let mut handle0=ch; consumer(&mut handle0, "rx") })();
    println(c.join());
    p.join();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "rx-keep:v1\n");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the multiline Willow fixture and ordered expected outputs form one async scalar/channel catalog, compiled once under GC stress to check values across suspension"
)]
fn async_catalog_50_cases() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
import std::collections::Array;

fn id_i64(x: i64) -> i64 { sleep(1); return x; }
fn plus(a: i64, b: i64) -> i64 { sleep(1); return a + b; }
fn flag(value: bool) -> bool { sleep(1); return value; }
fn half(value: f64) -> f64 { sleep(1); return value / 2.0; }
fn mark(value: String) -> String { sleep(1); return value + "!"; }
fn wrap(value: String) -> String { return mark(value); }
fn delayed_sum(a: i64, b: i64, c: i64) -> i64 {
    let values: Array<i64> = [a, b, c];
    let mut total = 0;
    for value in values { sleep(1); total = total + value; }
    return total;
}
fn range_sum(end: i64) -> i64 {
    let mut total = 0;
    for value in 1..end { sleep(1); total = total + value; }
    return total;
}
fn while_sum(end: i64) -> i64 {
    let mut total = 0;
    let mut value = 1;
    while value <= end { sleep(1); total = total + value; value = value + 1; }
    return total;
}
fn choose(cond: bool, a: i64, b: i64) -> i64 { sleep(1); return cond ? a : b; }
fn mutate_local(seed: i64) -> i64 {
    let mut value = seed;
    value = plus(value, 2);
    sleep(1);
    return value;
}
fn producer(ch: &mut Channel<i64>) -> i64 {
    sleep(1);
    ch.send(10);
    ch.send(20);
    ch.close();
    return 0;
}
fn consumer(ch: &mut Channel<i64>) -> i64 {
    let a = ch.recv();
    let b = ch.recv();
    return a + b;
}
fn string_producer(ch: &mut Channel<String>, prefix: String) -> i64 {
    sleep(1);
    ch.send(prefix + "-a");
    ch.send(prefix + "-b");
    ch.close();
    return 0;
}
fn string_consumer(ch: &mut Channel<String>) -> String {
    let a = ch.recv();
    let b = ch.recv();
    return a + b;
}
fn square(x: i64) -> i64 { return x * x; }
fn async_square(x: i64) -> i64 { sleep(1); return x * x; }
fn async_bool(value: i64) -> bool { sleep(1); return value > 0; }
fn async_text(value: String) -> String { sleep(1); return value + "?"; }
fn nested_left(x: i64) -> i64 {
    let y = plus(x, 1);
    sleep(1);
    return y + 1;
}
fn nested_right(x: i64) -> i64 {
    let y = nested_left(x);
    sleep(1);
    return y + 1;
}
fn count_down(seed: i64) -> i64 {
    let mut value = seed;
    while value > 0 { sleep(1); value = value - 1; }
    return value;
}
fn maybe_sleep(flag_value: bool) -> i64 {
    if flag_value { sleep(1); return 31; } else { sleep(1); return 32; }
}
fn array_pick(a: i64, b: i64, c: i64, index: i64) -> i64 { let values: Array<i64> = [a, b, c]; sleep(1); return values[index]; }
fn array_update() -> i64 {
    let mut values: Array<i64> = [1, 2, 3];
    values[1] = plus(values[0], values[2]);
    sleep(1);
    return values[1];
}
fn gc_string(value: String) -> String {
    gc_collect();
    sleep(1);
    gc_collect();
    return value + "*";
}
fn return_array() -> Array<i64> { sleep(1); return [4, 5, 6]; }
fn await_after_sleep(value: i64) -> i64 { sleep(1); return value; }

// Split into parts: one async fn holding all 50 cases would need more
// GC-managed frame slots than the frame's reference mask can describe.
fn main() {
    part1();
    part2();
    part3();
    part4();
}

fn part1() {
    println(id_i64(1));
    println(plus(1, 1));
    println(flag(true));
    println(flag(false));
    println(half(5.0));
    println(mark("hello"));
    println(wrap("wrap"));
    let s1 = id_i64(3);
    let s2 = id_i64(4);
    println(s1 + s2);
    let mut assigned = 0;
    assigned = plus(5, 5);
    println(assigned);
    id_i64(10);
    println(11);
    if true { sleep(1); println(12); }
    if false { println(0); } else { sleep(1); println(13); }
    println(while_sum(3));
    println(delayed_sum(1, 2, 3));
    println(range_sum(4));
    let h1 = spawn square(4);
    println(h1.join());
    let h2 = spawn async_square(5);
    println(h2.join());
    let ha = spawn async_square(2);
    let hb = spawn async_square(3);
    println(ha.join() + hb.join());
    let hc = spawn await_after_sleep(21);
    sleep(1);
    println(hc.join());
}

fn part2() {
    let ch = Channel<i64>::new();
    let p = spawn (|| { let mut handle0=ch; producer(&mut handle0) })();
    let c = spawn (|| { let mut handle0=ch; consumer(&mut handle0) })();
    println(c.join());
    p.join();
    let sch = Channel<String>::new();
    let sp = spawn (|| { let mut handle0=sch; string_producer(&mut handle0, "m") })();
    let sc = spawn (|| { let mut handle0=sch; string_consumer(&mut handle0) })();
    println(sc.join());
    sp.join();
    let buffered = Channel<i64>::new();
    buffered.send(0);
    buffered.close();
    println(buffered.recv());
    println(gc_string("live"));
    let array_value: Array<i64> = [4, 5];
    println(delayed_sum(array_value[0], array_value[1], 0));
}

fn part3() {
    println(choose(true, 27, 0));
    println(choose(false, 0, 28));
    println(plus(14, 15));
    println(plus(15, 16));
    println(maybe_sleep(true));
    println(maybe_sleep(false));
    println(nested_right(30));
    println(count_down(3));
    println(array_pick(40, 41, 42, 1));
    println(array_update());
    let returned = return_array();
    println(returned[2]);
    println(async_bool(1));
    println(async_bool(-1));
    println(async_text("text"));
    let j1 = spawn async_bool(2);
    println(j1.join());
    let j2 = spawn async_text("await");
    println(j2.join());
    let j3 = spawn half(3.0);
    println(j3.join());
}

fn part4() {
    let mut loop_total = 0;
    for n in 1..5 { sleep(1); loop_total = loop_total + n; }
    println(loop_total);
    let mut while_total = 0;
    let mut wi = 0;
    while wi < 3 { sleep(1); while_total = while_total + wi; wi = wi + 1; }
    println(while_total);
    sleep(0);
    println(48);
    sleep(-1);
    println(49);
    println(mutate_local(40));
    let j4 = spawn async_square(6);
    println(j4.join());
    println(delayed_sum(7, 8, 0));
    println(mark("last"));
    println(plus(25, 25));
}
"#,
    );
    assert!(ok, "{out}");
    assert_catalog_lines(
        &out,
        &[
            ("await_i64", "1"),
            ("await_add", "2"),
            ("await_bool_true", "true"),
            ("await_bool_false", "false"),
            ("await_f64", "2.5"),
            ("await_string", "hello!"),
            ("return_call_await", "wrap!"),
            ("sequential_awaits", "7"),
            ("assign_await", "10"),
            ("discard_await", "11"),
            ("await_in_if", "12"),
            ("await_in_else", "13"),
            ("await_in_while", "6"),
            ("await_in_array_for", "6"),
            ("await_in_range_for", "6"),
            ("spawn_sync_await", "16"),
            ("spawn_async_await", "25"),
            ("multiple_async_awaits", "13"),
            ("sleep_before_task_await", "21"),
            ("channel_i64", "30"),
            ("channel_string", "m-am-b"),
            ("closed_channel_buffered_value", "0"),
            ("gc_string_across_await", "live*"),
            ("array_param_across_await", "9"),
            ("ternary_true_after_await", "27"),
            ("ternary_false_after_await", "28"),
            ("await_add_again", "29"),
            ("await_add_second", "31"),
            ("if_true_return", "31"),
            ("if_false_return", "32"),
            ("nested_call_await", "33"),
            ("countdown_loop", "0"),
            ("array_index_after_await", "41"),
            ("array_assignment_await", "4"),
            ("async_return_array", "6"),
            ("spawn_bool_true", "true"),
            ("spawn_bool_false", "false"),
            ("async_text", "text?"),
            ("await_bool", "true"),
            ("await_string", "await?"),
            ("await_f64", "1.5"),
            ("main_range_loop", "10"),
            ("main_while_loop", "3"),
            ("zero_sleep", "48"),
            ("negative_sleep", "49"),
            ("mutate_local_after_await", "42"),
            ("spawn_square_again", "36"),
            ("array_sum_again", "15"),
            ("string_mark_again", "last!"),
            ("final_add", "50"),
        ],
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the multiline Willow fixture and ordered expected outputs form one async object catalog, compiled once under GC stress to check references and dispatch across suspension"
)]
fn async_object_catalog_50_cases() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
import std::collections::Array;

class Box {
    pub v: i64;
    pub fn get(self) -> i64 { return self.v; }
    pub fn copy(self) -> Box { return new Box(self.v); }
    pub static fn new(v: i64) -> Box { return new Box(v); }
}
// Shared objects are never written after construction (Sync, immutable shared fields);
// mutable state crosses tasks only inside a Mutex.
class Acc {
    pub total: i64;
    pub fn add(&mut self, n: i64) { self.total = self.total + n; }
    pub fn set(&mut self, n: i64) { self.total = n; }
}
class Note { pub body: String; }
class Slot { pub item: Option<Box>; }
class Holder { pub text: String; pub child: Option<Box>; }
class Pair { pub left: Box; pub right: Box; }
class FlagBox { pub ok: bool; }
class FloatBox { pub v: f64; }
class Node { pub v: i64; pub next: Option<Node>; }
interface Named extends Sync { fn name(self) -> String; }
interface Greeter extends Sync { fn name(self) -> String; fn greet(self) -> String { return "hi " + self.name(); } }
class User implements Named, Greeter { pub label: String; pub fn name(self) -> String { return self.label; } }
open class Animal { pub open fn score(self) -> i64 { return 1; } }
class Dog extends Animal { pub bonus: i64; pub override fn score(self) -> i64 { return self.bonus + 2; } }

fn read_value(b: Box) -> i64 { sleep(1); return b.v; }
fn read_method(b: Box) -> i64 { sleep(1); return b.get(); }
fn add_after(b: &mut Mutex<Acc>, n: i64) -> i64 { sleep(1); lock b as mut acc { acc.add(n); return acc.total; } }
fn set_after(b: &mut Mutex<Acc>, n: i64) -> i64 { sleep(1); lock b as mut acc { acc.set(n); return acc.total; } }
fn make_box(v: i64) -> Box { sleep(1); return new Box(v); }
fn same_box(b: Box) -> Box { sleep(1); return b; }
fn copy_after(b: Box) -> Box { sleep(1); return b.copy(); }
fn plus_i64(a: i64, b: i64) -> i64 { sleep(1); return a + b; }
fn holder_text(h: Holder) -> String { sleep(1); return h.text; }
fn update_note(note: &mut Mutex<Note>, suffix: String) -> String { sleep(1); lock note as mut n { n.body = n.body + suffix; return n.body; } }
fn child_value(h: Holder) -> i64 { sleep(1); return match h.child { Some(child) => child.v, None => 0 }; }
fn pair_sum(p: Pair) -> i64 { sleep(1); return p.left.v + p.right.v; }
fn array_sum(a: Box, b: Box, c: Box) -> i64 { let xs: Array<Box> = [a, b, c]; let mut total = 0; for x in xs { sleep(1); total = total + x.v; } return total; }
fn array_sum_gc(a: Box, b: Box) -> i64 { let xs: Array<Box> = [a, b]; gc_collect(); let mut total = 0; for x in xs { sleep(1); gc_collect(); total = total + x.v; } return total; }
fn box_producer(ch: &mut Channel<Box>) -> i64 { sleep(1); ch.send(new Box(9)); ch.send(new Box(10)); ch.close(); return 0; }
fn box_consumer(ch: &mut Channel<Box>) -> i64 { let a = ch.recv(); let b = ch.recv(); return a.v + b.v; }
fn return_boxes() -> Array<Box> { sleep(1); return [new Box(9), new Box(11)]; }
fn gc_box_value(b: Box) -> i64 { gc_collect(); sleep(1); gc_collect(); return b.v; }
fn gc_holder_text(h: Holder) -> String { gc_collect(); sleep(1); gc_collect(); return h.text; }
fn named_name(n: Named) -> String { sleep(1); return n.name(); }
fn greet_text(g: Greeter) -> String { sleep(1); return g.greet(); }
fn animal_score(a: Animal) -> i64 { sleep(1); return a.score(); }
fn option_box(opt: Option<Box>) -> i64 { sleep(1); return match opt { Option::Some(b) => b.v, Option::None => 0 }; }
fn result_box(r: Result<Box, String>) -> i64 { sleep(1); return match r { Result::Ok(b) => b.v, Result::Err(e) => 0 }; }
fn sound(n: Named) -> String { return match n { User(u) => u.name() + "!", _ => "?" }; }
fn named_sound(n: Named) -> String { sleep(1); return sound(n); }
fn async_sum_nodes(node: Option<Node>) -> i64 { sleep(1); let mut total = 0; let mut current = node; while current.is_some() { let value = current.unwrap(); total = total + value.v; current = value.next; } return total; }
fn choose_box(cond: bool, a: Box, b: Box) -> Box { sleep(1); return cond ? a : b; }
fn make_from_static(v: i64) -> Box { sleep(1); return Box::new(v); }
fn flag_value(f: FlagBox) -> bool { sleep(1); return f.ok; }
fn float_half(f: FloatBox) -> f64 { sleep(1); return f.v / 2.0; }
fn make_holder(text: String, value: i64) -> Holder { sleep(1); return new Holder(text, Some(new Box(value))); }
fn holder_child_copy_value(h: Holder) -> i64 { sleep(1); return match h.child { Some(child) => child.copy().v, None => 0 }; }
fn user_producer(ch: &mut Channel<User>) -> i64 { sleep(1); ch.send(new User("chan")); ch.close(); return 0; }
fn user_consumer(ch: &mut Channel<User>) -> String { let u = ch.recv(); return u.name(); }
fn nested_box(v: i64) -> Box { return make_box(v); }

// Split into parts: one async fn holding all 50 cases would need more
// GC-managed frame slots than the frame's reference mask can describe.
fn main() {
    part1();
    part2();
    part3();
    part4();
}

fn part1() {
    println(read_value(new Box(1)));
    println(read_method(new Box(2)));
    let mut b3 = Mutex::new(new Acc(3));
    println(add_after(&mut b3, 1));
    lock b3 as acc { println(acc.total); }
    let b5 = make_box(5);
    println(b5.v);
    let b6 = same_box(b5);
    println(b6.v);
    let mut alias = b3;
    println(add_after(&mut alias, 3));
    lock b3 as acc { println(acc.total); }
    println(set_after(&mut b3, 9));
    let mut snapshot = 0;
    lock b3 as acc { snapshot = acc.total; }
    println(snapshot);
    let h = new Holder("a", Some(new Box(snapshot)));
    println(holder_text(h));
    let mut note = Mutex::new(new Note("a"));
    println(update_note(&mut note, "b"));
    lock note as n { println(n.body); }
    println(child_value(h));
    let empty = new Holder("empty", None);
    println(child_value(empty));
    let pair = new Pair(new Box(7), new Box(8));
    println(pair_sum(pair));
    println(array_sum(new Box(1), new Box(2), new Box(3)));
}

fn part2() {
    let mut arr: Array<Box> = [new Box(4), new Box(5)];
    arr[1] = make_box(18);
    println(arr[1].v);
    let ch = Channel<Box>::new();
    let p = spawn (|| { let mut handle0=ch; box_producer(&mut handle0) })();
    let c = spawn (|| { let mut handle0=ch; box_consumer(&mut handle0) })();
    println(c.join());
    p.join();
    let boxes = return_boxes();
    println(boxes[0].v + boxes[1].v);
    let j = spawn make_box(21);
    println((j.join()).v);
    let jr = spawn read_value(new Box(22));
    println(jr.join());
    let shared = new Box(20);
    let r1 = spawn read_value(shared);
    let r2 = spawn read_method(shared);
    println(r1.join() + r2.join());
    println(gc_box_value(new Box(24)));
    println(gc_holder_text(new Holder("gc", Some(new Box(1)))));
}

fn part3() {
    let u = new User("Ada");
    println(named_name(u));
    println(greet_text(u));
    println(animal_score(new Dog(26)));
    println(option_box(Option::Some(new Box(29))));
    println(option_box(Option::None));
    println(result_box(Result::Ok(new Box(31))));
    println(result_box(Result::Err("bad")));
    println(named_sound(new User("Rex")));
    let n3 = new Node(3, None);
    let n2 = new Node(2, Some(n3));
    let n1 = new Node(1, Some(n2));
    println(async_sum_nodes(Some(n1)));
    println((choose_box(true, new Box(35), new Box(0))).v);
    println((choose_box(false, new Box(0), new Box(36))).v);
    let copied = copy_after(new Box(37));
    println(copied.v);
    let b38 = make_from_static(38);
    println(b38.get());
    let slot = new Slot(None);
    slot.item = Some(make_box(39));
    let h39 = new Holder("h", slot.item);
    println(child_value(h39));
    let b40 = new Acc(0);
    b40.total = plus_i64(20, 20);
    println(b40.total);
    println(flag_value(new FlagBox(true)));
    println(float_half(new FloatBox(84.0)));
    println(array_sum_gc(new Box(20), new Box(23)));
}

fn part4() {
    let h44 = make_holder("n", 44);
    println(child_value(h44));
    println(holder_child_copy_value(h44));
    let user_ch = Channel<User>::new();
    let up = spawn (|| { let mut handle0=user_ch; user_producer(&mut handle0) })();
    let uc = spawn (|| { let mut handle0=user_ch; user_consumer(&mut handle0) })();
    println(uc.join());
    up.join();
    let jh = spawn make_holder("j", 47);
    println(child_value(jh.join()));
    println((nested_box(48)).v);
    println(named_name(new User("last")));
    println(read_value(new Box(50)));
}
"#,
    );
    assert!(ok, "{out}");
    assert_catalog_lines(
        &out,
        &[
            ("object_param_field", "1"),
            ("object_method_after_await", "2"),
            ("object_mutation_return", "4"),
            ("object_mutation_visible", "4"),
            ("async_returns_object", "5"),
            ("same_object_return", "5"),
            ("alias_mutation_return", "7"),
            ("alias_mutation_visible", "7"),
            ("set_after_await_return", "9"),
            ("set_after_await_visible", "9"),
            ("string_field_read", "a"),
            ("string_field_update", "ab"),
            ("string_field_visible", "ab"),
            ("option_child_some", "9"),
            ("option_child_none", "0"),
            ("nested_pair_sum", "15"),
            ("object_array_sum", "6"),
            ("object_array_assignment", "18"),
            ("object_channel_sum", "19"),
            ("async_returns_object_array", "20"),
            ("spawn_returns_object", "21"),
            ("spawn_reads_object", "22"),
            ("two_tasks_read_same_object", "40"),
            ("gc_object_across_await", "24"),
            ("gc_string_field_across_await", "gc"),
            ("interface_dispatch_after_await", "Ada"),
            ("interface_default_after_await", "hi Ada"),
            ("virtual_dispatch_after_await", "28"),
            ("option_some_object", "29"),
            ("option_none_object", "0"),
            ("result_ok_object", "31"),
            ("result_err_object", "0"),
            ("interface_downcast_after_await", "Rex!"),
            ("nullable_chain_sum", "6"),
            ("ternary_object_true", "35"),
            ("ternary_object_false", "36"),
            ("copy_method_after_await", "37"),
            ("static_constructor_after_await", "38"),
            ("nullable_field_assignment_await", "39"),
            ("field_assignment_await_scalar", "40"),
            ("bool_field_after_await", "true"),
            ("f64_field_after_await", "42.0"),
            ("gc_object_array_after_await", "43"),
            ("async_returns_nested_holder", "44"),
            ("copy_nullable_child", "44"),
            ("channel_user_object", "chan"),
            ("await_holder_then_continue", "47"),
            ("nested_async_object_return", "48"),
            ("interface_gc_final", "last"),
            ("final_object_read", "50"),
        ],
    );
}

#[test]
fn async_method_instance_static_and_gc_values() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
class Counter {
    pub value: i64;
    pub fn add_after(&mut self, n: i64) -> i64 {
        sleep(1);
        self.value = self.value + n;
        return self.value;
    }
    pub static fn twice(n: i64) -> i64 {
        sleep(1);
        return n * 2;
    }
}
class Label {
    pub text: String;
    pub fn suffix(self, s: String) -> String {
        sleep(1);
        gc_collect();
        return self.text + s;
    }
}
fn main() {
    let mut c = new Counter(10);
    let first = c.add_after(5);
    println(first);
    let task = spawn c.add_after(7);
    println(task.join());
    println(c.value);
    let doubled = Counter::twice(4);
    println(doubled);
    c.value = Counter::twice(6);
    println(c.value);
    let label = new Label("async");
    let text = label.suffix("-method");
    println(text);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "15\n22\n22\n8\n12\nasync-method\n");
}

#[test]
fn async_method_dispatch_and_interface_task_surface() {
    let (out, ok) = compile_and_run_gc_stress(
        r#"
open class Base {
    pub open fn score(self) -> i64 {
        sleep(1);
        return 1;
    }
}
class Child extends Base {
    pub override fn score(self) -> i64 {
        sleep(1);
        return 9;
    }
}
interface AsyncGetter extends Sync {
    fn get(self) -> i64;
}
class Box implements AsyncGetter {
    pub v: i64;
    pub fn get(self) -> i64 {
        sleep(1);
        return self.v;
    }
}
fn main() {
    let b: Base = new Child();
    let score = b.score();
    println(score);
    let g: AsyncGetter = new Box(6);
    let value = (spawn g.get()).join();
    println(value);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "9\n6\n");
}

#[test]
fn async_method_return_task_handle_annotation_is_rejected() {
    assert_compile_error_contains(
        r#"
class Bad {
    fn work(self) -> Task<i64> {
        return 1;
    }
}
fn main() {}
"#,
        &["error[E0201]", "Task<i64>"],
    );
}

#[test]
fn channel_void_tail_calls_execute_once_before_cleanup() {
    for cleanup in ["", "defer println(9);"] {
        for invocation in ["let task = spawn work(); task.join();", "work();"] {
            let source = format!(
                "fn send(c:&mut Channel<i64>){{c.send(7);}} fn main(){{let c=Channel<i64>::new();let work=||{{{cleanup}let mut local=c;send(&mut local)}};{invocation}println(c.recv());}}"
            );
            let (output, ok) = compile_and_run(&source);
            assert!(ok, "{source}: {output}");
            assert_eq!(
                output,
                if cleanup.is_empty() { "7\n" } else { "9\n7\n" },
                "{source}"
            );
        }
    }
}
