{ pkgs, lib, config, inputs, ... }:

{
  # https://devenv.sh/languages/
  languages.rust.enable = true;

  # bubblewrap sandboxes `replay` and `eval` (Linux only).
  packages = [ pkgs.bubblewrap ];

  # https://devenv.sh/tests/
  # Offline gate: formatting, lints, unit + Hegel property + integration
  # tests, and eval task validation. No API key or network needed.
  enterTest = ''
    set -euo pipefail
    cargo fmt --all -- --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    cargo run --quiet -- eval --validate
  '';

  # https://devenv.sh/git-hooks/
  git-hooks.hooks.rustfmt.enable = true;
  git-hooks.hooks.clippy.enable = true;
}
