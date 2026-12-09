use super::{hosts, scene};
use crate::app::launch_options::parse_launch_options;
use scene::resolve_requested_asset;

pub(crate) fn run() {
    let launch_options = match parse_launch_options(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("usdview: {error}");
            std::process::exit(2);
        }
    };
    let (mut asset_path, asset_root) = resolve_requested_asset(launch_options.asset_argument.clone());
    if launch_options.idle {
        asset_path.clear();
    }
    let benchmark_scenario = launch_options
        .benchmark_scenario
        .as_deref()
        .and_then(crate::diagnostics::performance::BenchmarkScenarioId::from_code);
    let is_s8 = benchmark_scenario
        == Some(
            crate::diagnostics::performance::BenchmarkScenarioId::S8NativeNoLiveStage,
        );

    // Hold one renderer owner for this workspace until the selected host exits.
    let _workspace_owner = match std::env::var_os("USDHUB_PROJECT_WORKSPACE_REGISTRY") {
        Some(path) => match hosts::owner::RenderOwnerLease::acquire(std::path::Path::new(&path)) {
            Ok(lease) => Some(lease),
            Err(error) => {
                if launch_options.headless {
                    if let Err(receipt_error) = hosts::native::mode_handoff::record_preownership_failure(hosts::native::mode_handoff::Mode::Remote) {
                        eprintln!("usdview: cannot record pre-ownership failure: {receipt_error}");
                    }
                }
                eprintln!("usdview: {error}"); return;
            }
        },
        None => None,
    };
    if launch_options.headless {
        hosts::headless::run(&launch_options, &asset_path, asset_root, is_s8);
        // The headless App and its resources are gone. Explicitly release the
        // workspace lease before publishing the qualified source handoff.
        if let Ok(Some(request)) = hosts::native::mode_handoff::sealed_remote_request() {
            drop(_workspace_owner);
            if let Err(error) = hosts::native::mode_handoff::finish(&request, true, None) {
                eprintln!("usdview: cannot publish source release: {error}");
            }
        } else if hosts::native::mode_handoff::target_abort_sealed(hosts::native::mode_handoff::Mode::Remote).unwrap_or(false) {
            drop(_workspace_owner);
            if let Err(error) = hosts::native::mode_handoff::finish_target_abort(hosts::native::mode_handoff::Mode::Remote) {
                eprintln!("usdview: cannot publish target release: {error}");
            }
        }
    } else {
        hosts::mara::run(&launch_options, &asset_path, asset_root, is_s8);
    }
}
