# Wu Extensions

This directory contains extensions that ship with the Wu repository and are maintained alongside it.

## Structure

Wu includes support for a number of languages without requiring an extension. Those languages can be found under [`crates/languages/src`](../crates/languages/src).

Support for other languages is done via extensions. The extensions in this directory use the same [zed_extension_api](https://docs.rs/zed_extension_api/latest/zed_extension_api/) as extensions from the Zed extension registry, which Wu can install, for providing [language servers](https://zed.dev/docs/extensions/languages#language-servers), [tree-sitter grammars](https://zed.dev/docs/extensions/languages#grammar) and [tree-sitter queries](https://zed.dev/docs/extensions/languages#tree-sitter-queries).

## Dev Extensions

See the docs for [Developing an Extension Locally](https://zed.dev/docs/extensions/developing-extensions#developing-an-extension-locally) for how to work with one of these extensions. The same steps apply in Wu.

### ACP agent contributions

In development builds, an ACP extension must return an absolute executable path, for example by resolving its executable with `worktree.which`. Its manifest must declare a matching `process:exec` capability. The user's `granted_extension_capabilities` must also contain a matching grant for that executable path and its arguments. The default wildcard grant does not authorize an ACP launch. Restart Wu after changing the host grants.

Command discovery has no worktree or shell environment. Leave the returned command's `env` empty. Wu starts the approved executable with a limited environment and cancels its ACP sessions when the extension unloads. An approved ACP executable is a host process and has the operating system permissions of the Wu user.
