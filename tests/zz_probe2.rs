mod common;
use common::Fixture;

fn run(label: &str, keys: &[&str]) {
    let mut f = Fixture::new("x\na/b\ny\n");
    f.feed(keys.iter().copied());
    println!("{label} -> line={} text={:?} statuses={:?}", f.line(), f.text(), f.host.statuses);
}

#[test]
fn probes() {
    run(":/a\\/b<CR>", &[":", "/", "a", "\\", "/", "b", "<CR>"]);
    run(":/a/b<CR>", &[":", "/", "a", "/", "b", "<CR>"]);
    run(":/y<CR>", &[":", "/", "y", "<CR>"]);
    run(":/nope<CR>", &[":", "/", "n", "o", "p", "e", "<CR>"]);
    run(":/b<CR>", &[":", "/", "b", "<CR>"]);
}
