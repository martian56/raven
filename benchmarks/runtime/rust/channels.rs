use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    let (producers, per) = (4, 250000i64);
    let (tx, rx) = sync_channel::<i64>(256);
    let rx = Arc::new(Mutex::new(rx));
    let mut handles = Vec::new();
    for _ in 0..producers {
        let tx = tx.clone();
        handles.push(thread::spawn(move || {
            for i in 0..per {
                tx.send(i).unwrap();
            }
        }));
    }
    drop(tx);
    let mut consumers = Vec::new();
    for _ in 0..producers {
        let rx = Arc::clone(&rx);
        consumers.push(thread::spawn(move || {
            let mut s = 0i64;
            for _ in 0..per {
                s += rx.lock().unwrap().recv().unwrap();
            }
            s
        }));
    }
    let total: i64 = consumers.into_iter().map(|c| c.join().unwrap()).sum();
    for h in handles {
        h.join().unwrap();
    }

    let (ping_tx, ping_rx) = sync_channel::<i64>(0);
    let (pong_tx, pong_rx) = sync_channel::<i64>(0);
    let rounds = 100000;
    thread::spawn(move || {
        for _ in 0..rounds {
            let v = ping_rx.recv().unwrap();
            pong_tx.send(v + 1).unwrap();
        }
    });
    let mut v = 0;
    for _ in 0..rounds {
        ping_tx.send(v).unwrap();
        v = pong_rx.recv().unwrap();
    }
    println!("{}", total + v);
}
