#[path = "common/mod.rs"]
mod common;
use common::edit;
#[test]
fn probe() {
    let cases: &[(&str, usize, &str)] = &[
        ("-1.5\n", 0, "<C-a>"),
        ("-1.5\n", 2, "<C-a>"),
        ("-1.5\n", 1, "<C-a>"),
        ("1.5\n", 1, "<C-a>"),
        ("-10\n", 0, "<C-a>"),
    ];
    for (t, c, k) in cases {
        let f = edit(t, 0, *c, &[k]);
        println!("{:?} @{} => {:?} cursor={}", t, c, f.text(), f.vim.cursor.offset);
    }
}
