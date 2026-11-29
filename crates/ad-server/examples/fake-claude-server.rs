//! The fake claude as a program, for this crate's CL tests (see `ad_claude::fake`).

fn main() {
    std::process::exit(ad_claude::fake::main());
}
