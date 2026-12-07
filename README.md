<p align="center">English | <a href="README.zh-CN.md">中文</a></p>

<div align="center">
  <img src="crates/wu/resources/app-icon.png" alt="Wu" width="128">
  <h1>Wu</h1>
  <p>The fast, native code editor and agent workspace.</p>
  <p>Written in Rust. Batteries included.</p>
  <p><a href="#download"><strong>Download</strong></a></p>
</div>

---

Wu is a fast, native code editor written in Rust, with a clean, modern design and coding agents built in. The name comes from [wu wei](https://en.wikipedia.org/wiki/Wu_wei): effortless action. Wu is a fork of [Zed](https://github.com/zed-industries/zed) but diverges heavily from it.

## Features

- ⚡ **Native and fast.** No Electron or webviews. Renders on the GPU.
- 🍃 **Lightweight.** Lower memory footprint than VS Code and Zed. See [benchmarks](https://github.com/dstrml/wu/blob/main/docs/memory-benchmark.md).
- 👾 **Coding agents included.** Built-in support for Claude Code, Codex, OpenCode, and Antigravity.
- ✨ **Beautiful by default.** Clean, modern look with a delightful UX.
- 🤫 **Completely private.** No account or telemetry. Wu never sends your usage data anywhere.

## Download

On macOS and Linux, run:

```sh
curl -fsSL https://wu.dstrml.org/install.sh | sh
```

Or with [Homebrew](https://brew.sh) on macOS:

```sh
brew install dstrml/wu/wu
```

For Windows, download the [installer](https://github.com/dstrml/wu/releases/latest/download/Wu-x86_64.exe).

<details>
<summary>Or install manually</summary>

- [macOS (Apple Silicon)](https://github.com/dstrml/wu/releases/latest/download/Wu-aarch64.dmg)
- [macOS (Intel)](https://github.com/dstrml/wu/releases/latest/download/Wu-x86_64.dmg)
- [Windows x86-64](https://github.com/dstrml/wu/releases/latest/download/Wu-x86_64.exe)
- [Linux x86-64](https://github.com/dstrml/wu/releases/latest/download/wu-linux-x86_64.tar.gz)
- [Linux AArch64](https://github.com/dstrml/wu/releases/latest/download/wu-linux-aarch64.tar.gz)

See [INSTALL.md](https://github.com/dstrml/wu/blob/main/docs/INSTALL.md) for more.
</details>

---

![Wu screenshot](https://wu.dstrml.org/screenshot.png)

## Docs

See [docs](https://wu.dstrml.org).

### Native DeepSeek agent

Set `WU_NATIVE_DEEPSEEK_API_KEY` in the environment of the Wu process, then
choose **DeepSeek** in a new agent chat. Set `WU_NATIVE_DEEPSEEK_MODEL` to
override the default `deepseek-flash` model. Set `WU_NATIVE_DEEPSEEK_LOOP` to
`native-programmatic` to have the model write Rhai scripts that call tools and
return only the results it needs, instead of calling one tool per step.

The agent can read unsaved editor text and diagnostics. Approved edits stay in
the buffer until you save, and one Undo reverses each tool edit. Prompts and
tool results used by the model are sent to DeepSeek.

## Building

Wu builds the same way Zed does. See the [Zed development docs](https://zed.dev/docs/development).

## Licensing

Wu is licensed under GPL-3.0-or-later with Apache-2.0 components where marked. See [LICENSE-GPL](./LICENSE-GPL) and [LICENSE-APACHE](./LICENSE-APACHE).

## Acknowledgements

Thanks to the Zed team for building an excellent editor and releasing it as open source. Wu would not exist without their work.
