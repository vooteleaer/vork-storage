//! Times opening live views (ADR-0041): the 200 newest rows by `mtime`, and a
//! `month` group view of `mtime`, each twice: the first open builds the view
//! on the daemon (cold), the second joins the shared one.
//! `cargo run --release -p libvork --example view_timing -- [STORE] LIB`
use libvork::{Client, Request, WindowSpec};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (store, lib) = match args.as_slice() {
        [lib] => (libvork::default_store_dir(), lib.clone()),
        [store, lib] => (store.into(), lib.clone()),
        _ => panic!("usage: view_timing [STORE] LIB"),
    };
    let mut held = Vec::new();
    for pass in ["cold", "shared"] {
        let t = std::time::Instant::now();
        let req = Request::ViewOpen { libraries: vec![lib.clone()], terms: vec![], order: vec!["-mtime".into()], keys: vec!["mtime".into()], blocks: false, window: WindowSpec::Start { pos: 0, len: 200 } };
        let v = libvork::View::open(Client::connect(&store).await.expect("vorkd"), req).await.expect("view");
        println!("view mtime desc, window 200 ({pass}): {:.3} s, {} rows total", t.elapsed().as_secs_f64(), v.total);
        held.push(v);
    }
    let mut groups = Vec::new();
    for pass in ["cold", "shared"] {
        let t = std::time::Instant::now();
        let req = Request::GroupOpen { libraries: vec![lib.clone()], terms: vec![], key: "mtime".into(), bucket: "month".into(), order: vec![], desc: true, keys: vec![], blocks: false, window: WindowSpec::Start { pos: 0, len: 50 } };
        let v = libvork::GroupView::open(Client::connect(&store).await.expect("vorkd"), req).await.expect("groups");
        println!("groups mtime by month ({pass}): {:.3} s, {} groups", t.elapsed().as_secs_f64(), v.total);
        groups.push(v);
    }
    for v in held {
        let _ = v.close().await;
    }
    for v in groups {
        let _ = v.close().await;
    }
}
