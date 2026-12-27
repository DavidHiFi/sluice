# Contributing to Sluice

Thanks for helping. Bug reports, ideas and pull requests are all welcome.

## Reporting a bug

[Open an issue](https://github.com/DavidHiFi/sluice/issues/new/choose) and include:

- what you did, what you expected and what happened instead
- your Windows version, your browser, and the app version from **About**
- a public example that shows the same problem, with private links and sign-in details removed
- the error text, without cookies, keys or personal information

## Suggesting a feature

Open an issue that describes what you want to do and why. A screenshot or a mock-up helps.

## Sending a pull request

1. Fork the repo and create a branch from `main`.
2. Use stable Rust, Node.js and the Visual Studio C++ build tools on Windows. To redraw the icons you also need Python with Pillow and resvg_py.
3. Before you push, run these and make sure they pass:
   ```powershell
   cargo clippy --workspace --all-targets
   cargo test --workspace   # a debug build: the window tests find rows by the names only debug builds keep
   node --test extension/tests/*.test.*
   ```
4. Keep each pull request to one change, and say in the description how you tested it.

The window is Slint (`app/ui`) and follows the Catppuccin Mocha colours in `app/ui/theme.slint`. Use those colours, never new ones. The engine library's commands are listed in `docs/engine-library.md`. Change that file when you change the commands.

## License

By contributing, you agree that your work is released under this repo's [Apache-2.0 license](LICENSE).
