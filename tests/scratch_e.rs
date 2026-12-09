mod common;
use common::Fixture;
fn p(name: &str, text: &str, cmds: &[&str]) {
    let mut f = Fixture::new(text);
    for c in cmds { for ch in c.chars() { f.feed([ch.to_string()]); } }
    f.feed(["<CR>"]);
    println!("{name:30} text={:?} line={} st={:?}", f.text(), f.line(), f.host.statuses);
}
#[test]
fn scan() {
    p(":s/^/x/", "ab\ncd\n", &[":%s/^/x/"]);
    p(":s/$/x/", "ab\ncd\n", &[":%s/$/x/"]);
    p(":s/\\n/,/", "ab\ncd\n", &[":%s/\\n/,/"]);
    p(":g/ab/d", "ab\ncd\nab\n", &[":g/ab/d"]);
    p(":v/ab/d", "ab\ncd\nab\n", &[":v/ab/d"]);
    p(":norm A!", "ab\ncd\n", &[":%norm A!"]);
    p(":set ts=0", "ab\n", &[":set ts=0"]);
    p(":set sw=0", "ab\n", &[":set sw=0"]);
    p(":set tw=0", "ab\n", &[":set tw=-1"]);
    p(":retab!", "a\n\tb\n", &[":%retab!"]);
    p(":j!", "a\nb\n", &[":%j!"]);
    p(":d a", "a\nb\n", &[":d a"]);
    p(":pu=1+1", "abc\n", &[":pu=1+1"]);
    p(":t$", "a\nb\n", &[":1t$"]);
    p(":m0", "a\nb\n", &[":2m0"]);
    p(":s/a/b/1000", "a\n", &[":s/a/b/1000"]);
    p(":s/x/y/0", "xxx\n", &[":s/x/y/0"]);
    p(":2,1d", "a\nb\nc\n", &[":2,1d"]);
    p(":1,1d 0", "a\nb\n", &[":1d 0"]);
    p(":>,<", "a\nb\n", &[":>,<"]);
}
