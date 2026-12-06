use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    let workers = 8;
    let per = 500000;
    let boxes: Vec<Arc<Mutex<i64>>> = (0..workers).map(|_| Arc::new(Mutex::new(0))).collect();
    let handles: Vec<_> = boxes
        .iter()
        .map(|b| {
            let b = Arc::clone(b);
            thread::spawn(move || {
                for _ in 0..per {
                    *b.lock().unwrap() += 1;
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let total: i64 = boxes.iter().map(|b| *b.lock().unwrap()).sum();
    println!("{}", total);
}
