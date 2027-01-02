//! The `bloodpg` program. Everything is in the library.
#![forbid(unsafe_code)]

#[global_allocator]
static MEMORY: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> std::process::ExitCode {
    bloodpg::cli::main(std::env::args_os().skip(1)).into()
}
