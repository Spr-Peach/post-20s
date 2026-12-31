#![cfg_attr(all(not(debug_assertions), feature = "desktop"), windows_subsystem = "windows")]

use ring_a_ling_lib::cli::{print_cli_help, run_cli_subcommand};
use ring_a_ling_lib::start_core_server;
use ring_a_ling_lib::sync::stop_all_instances_for_quit;

fn main() {
    let mut port: u16 = std::env::var("RAL_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(47820);
    let mut headless = false;
    let mut cli_args: Vec<String> = Vec::new();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--ral-port" if i + 1 < raw_args.len() => {
                if let Ok(num) = raw_args[i + 1].parse::<u16>() {
                    port = num;
                }
                i += 1;
            }
            "--headless" => headless = true,
            "--help" | "-h" => {
                print_cli_help();
                return;
            }
            other => cli_args.push(other.to_string()),
        }
        i += 1;
    }

    if !cli_args.is_empty() {
        let code = run_cli_subcommand(port, &cli_args);
        std::process::exit(code);
    }

    #[cfg(feature = "desktop")]
    if !headless {
        ring_a_ling_lib::run_tauri(port);
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let (app, actual_port) = start_core_server(port).await.unwrap_or_else(|e| {
            eprintln!("[Ring-a-ling] {e}");
            std::process::exit(1);
        });
        println!("[Ring-a-ling] headless service running on http://127.0.0.1:{actual_port}");
        let _ = tokio::signal::ctrl_c().await;
        stop_all_instances_for_quit(&app).await;
        println!("[Ring-a-ling] 已退出");
    });
}
