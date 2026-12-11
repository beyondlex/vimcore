mod common;
use common::edit;
fn main() {
    let cases: &[(&str, usize, usize, &str)] = &[
        ("-1.5\n", 0, 0, "<C-a>"),
        ("-1.5\n", 0, 2, "<C-a>"),
        ("-1.5\n", 0, 1, "<C-a>"),
        ("1.5\n", 0, 1, "<C-a>"),
    ];
    for (t, l, c, k) in cases {
        let f = edit(t, *l, *c, &[k]);
        println!("{:?} @{} => {:?} cursor={}", t, c, f.text(), f.vim.cursor.offset);
    }
}
