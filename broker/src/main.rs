use zed_threads_broker::cli;

fn main() {
    // Run multi-call `zed` shim BEFORE building the tokio runtime so pass-through stays <15ms.
    let args = cli::shim::maybe_dispatch_zed_shim();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to initialize tokio runtime");
    let exit_code = rt.block_on(cli::run_cli(args));
    std::process::exit(exit_code);
}
