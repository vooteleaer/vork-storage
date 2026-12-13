//! Times a whole-library query through the shared cache (ADR-0040): run it
//! twice; the second run reads the cache file and asks vorkd only changes.
//! `cargo run --release -p libvork --example query_cache -- STORE LIB`
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (store, ns) = (std::path::PathBuf::from(&args[1]), &args[2]);
    let mut c = libvork::Client::connect(&store).await.expect("vorkd");
    let t = std::time::Instant::now();
    let n = libvork::shared_query_cache().lock().unwrap().query(&mut c, ns, &["has:path".to_string()]).await.expect("query").len();
    println!("{n} records in {:.2} s", t.elapsed().as_secs_f64());
    libvork::flush_query_cache();
}
