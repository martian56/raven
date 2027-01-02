// A leaf is None: no version of this program allocates its leaves.
struct Tree {
    l: Option<Box<Tree>>,
    r: Option<Box<Tree>>,
}

fn make(d: i32) -> Option<Box<Tree>> {
    if d == 0 {
        return None;
    }
    Some(Box::new(Tree { l: make(d - 1), r: make(d - 1) }))
}

fn check(t: &Option<Box<Tree>>) -> i64 {
    match t {
        Some(t) => 1 + check(&t.l) + check(&t.r),
        None => 1,
    }
}

fn main() {
    let mut total = 0;
    for _ in 0..40 {
        let t = make(16);
        total += check(&t);
    }
    println!("{}", total);
}
