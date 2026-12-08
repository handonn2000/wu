# Wu vs. Zed vs. VS Code: memory benchmarks

Wu used less settled process memory than Zed and VS Code in every measured stage of this comparison:

1. **Zed:** Wu used 9.0–10.0% less at idle and 6.7–58.2% less in the workspace workflow.
2. **VS Code:** Wu used 48% less at idle and 14.5–38.6% less in the workspace workflow.

Tested using the official Linux ARM64 releases of [Wu 1.0.10](https://github.com/dstrml/wu/releases/tag/v1.0.10), [Zed 1.21.0](https://github.com/zed-industries/zed/releases/tag/v1.21.0), and [VS Code 1.139.1](https://code.visualstudio.com/updates/v1_139).

> These are software-rendered Linux VPS results. All editors ran real graphical interfaces through Xvfb and Mesa llvmpipe, which renders on the CPU. The numbers are not estimates of memory use on a hardware-GPU desktop.

## Results

All values are **MiB of total process-tree PSS**, where lower is better. Totals include the editor and its running child processes. Each value is the median of three independent runs' settled-memory medians.

### Idle

| Scenario | VS Code | Zed | Wu | Less than VS Code | Less than Zed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Welcome window | 743.5 | 420.4 | 382.5 | 48.5% | 9.0% |
| Repository open, no source file open | 725.2 | 423.7 | 381.2 | 47.4% | 10.0% |

### Workspace workflow

A snapshot of Wu's source repository, with language servers disabled to measure editor operations separately.

| Stage | VS Code | Zed | Wu | Less than VS Code | Less than Zed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Open 20 source files | 826.2 | 554.3 | 516.9 | 37.4% | 6.7% |
| Edit, save, and scroll | 797.6 | 557.2 | 518.8 | 35.0% | 6.9% |
| Search the repository | 823.6 | 1395.3 | 582.9 | 29.2% | 58.2% |
| Navigate and search a large log | 1326.3 | 1633.9 | 832.7 | 37.2% | 49.0% |
| Generate terminal output | 1405.5 | 1664.4 | 862.8 | 38.6% | 48.2% |
| Close tabs, retaining project state | 1007.1 | 1631.0 | 860.9 | 14.5% | 47.2% |

The workflow performs 20 verified edit/save cycles, three targeted repository searches, navigation and search in a 200,000-line log (21.9 MiB), and 20,000 lines of integrated-terminal output. The terminal retains 10,000 lines of scrollback.

## How we measured

- **Host:** Ubuntu 26.04 ARM64 VM, 6 Neoverse-N1 vCPUs, 7.7 GiB RAM, 1280 × 800 virtual display, no GPU.
- **Isolation:** Fresh profiles and project copies for active runs. Automatic updates and telemetry disabled, no accounts signed in.
- **Sampling:** `/proc/PID/smaps_rollup` across each editor's process tree. Active runs: 10 s warmup, ~0.5 s sampling during workflows, then 5 s settle and 6 samples per stage. Idle runs: 30 s settle, then 10 samples at 1s.
- **Coverage:** 9 active sessions (54 stages, 2,435 samples) and 18 idle sessions (180 samples). Zero swap PSS in all measured processes.
- **Validation:** Matching input-file hashes, saved-edit checks, terminal completion, per-process accounting checks, and window screenshots.

## Scope and limitations

Software-rendering allocations contribute to these results. Hardware-GPU desktops, other operating systems, larger dependency graphs, signed-in AI features, debugging, and long editing sessions may behave differently.

## Reproduce

See the [benchmark runner](../script/memory-benchmark-linux.py). It supports Linux and requires Python 3.11+, Xvfb, `xauth`, `dbus-run-session`, `xdotool`, `xwininfo`, `xclip`, ImageMagick, and a working Vulkan driver.

## Runtime profiles

`wu --profile minimal` starts without agents, the terminal, Git, the debugger, code navigation panels, previews or extensions. On macOS it uses 16.8% less memory than the standard profile at idle. An `agent-focus` profile, in the table below, used about the same as standard and was removed.

| Profile | Footprint (MB) | Less than standard |
| --- | ---: | ---: |
| standard | 143 | |
| minimal | 119 | 16.8% |
| agent-focus | 142 | 0.7% |

Most of what a profile leaves out is heap memory: at idle, standard holds 48 MB of small allocations and minimal 27 MB, 44% less. The rest of the footprint is about the same in every profile, chiefly 67 MB of window surfaces that the GPU draws into, which depend on the window and the display, not on the plugins that run.

- **Host:** Apple M3 Pro, 18 GiB RAM, macOS 27.2.1, built-in Retina display at 3024 × 1964.
- **Build:** a local release build of `5d51032` with `--features gpui_platform/runtime_shaders`, since the machine has no Metal compiler. Shaders are then compiled when Wu starts instead of when it is built.
- **Method:** `RUNS=5 SETTLE_SECONDS=20 PROFILES="standard minimal agent-focus" script/memory-benchmark --profiles`, which launches each profile with a throwaway data directory on its welcome window, waits 20 seconds and sums `footprint(1)` over the process tree. Values are medians of five runs.

### Comparing profiles on Linux

Use the same Wu package and display settings for both profiles. The profile runner reports total process-tree PSS, binary size and median time to first visible window for each profile. The startup measurement includes polling for the window and uses fresh user data, with no attempt to clear the OS page cache.

```sh
xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- \
  script/memory-benchmark --wu /path/to/wu-editor --profiles standard minimal --scenario idle
xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- \
  script/memory-benchmark --wu /path/to/wu-editor --profiles standard minimal --scenario workspace
```

The profile workload runs the same file opening, editing, search, large log and tab closing stages in both profiles. It omits terminal output because the minimal profile leaves out the terminal. The editor comparison still includes that phase.

Desktop `minimal` omits the debug adapter store. To measure a remote server without that store, set `WU_REMOTE_PROFILE=headless-minimal` in the server process environment. Use a client profile without debugging for that comparison.

On the macOS toolchain configured to use LLD, warm the release build and measure the next link with `cargo rustc -p wu --release --bin wu --features gpui_platform/runtime_shaders -- -C link-arg=-Wl,--time-trace=/tmp/wu-link.json`. The trace's `Total ExecuteLinker` duration measures the linker itself. Compare traces from equivalent feature sets and toolchains.

### Startup, binary size and link time on macOS

Measured on the same M3 Pro, comparing release builds of `8bb9d5d` and of the lifecycle, extension and optional-debugger changes after it, both with `--features gpui_platform/runtime_shaders`.

| Measure | `8bb9d5d` | After the changes |
| --- | --- | --- |
| Time to first window, standard | 288 ms | 288 ms |
| Time to first window, minimal | 288 ms | 288 ms |
| Release binary | 257.08 MB | 257.35 MB |
| Link of `wu` (`Total ExecuteLinker`) | not measured | 1.06 s |

Time to first window is the median of seven launches per profile and build, alternating builds, after one warm-up launch each. Each launch uses a throwaway `--user-data-dir` with `ZED_STATELESS=1` and polls `CGWindowListCopyWindowInfo` every 20 ms for a normal-layer window owned by the process. The window appears before the profile's feature groups finish loading, so this measure doesn't separate profiles.

### Time until a profile's plugins are active on macOS

Wu logs `the <profile> profile's plugins were active <n> ms after launch` once every plugin of the profile has activated. Measured on the same M3 Pro with a release build of `9474a07`:

| Profile | Plugins active after launch | Faster than standard |
| --- | ---: | ---: |
| standard | 170 ms | |
| minimal | 165 ms | 3% |
| agent-focus | 146 ms | 14% |
| creator | 171 ms | -1% |

Values are medians of seven launches per profile, alternating profiles, after one warm-up round. Each launch uses a throwaway `--user-data-dir` with `ZED_STATELESS=1` and reads the line from `~/Library/Logs/Wu/Wu.log`. The medians differ by 25 ms at most, while launches of one profile varied by 20 to 106 ms: most of the startup time is spent before plugins activate, so leaving feature groups out barely changes it. `agent-focus` was faster than standard in six of seven rounds, but `minimal`, which leaves out more, was not, so the cause of that lead is unknown. With 0.7% less memory and no clear startup gain, `agent-focus` was removed after this measurement.
