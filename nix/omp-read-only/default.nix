{
  lib,
  runCommand,
  cargo,
  rustPlatform,
  rustc,
  stdenv,
  bubblewrap,
  bash,
  closureInfo,
  writeText,
  runtime ? "/opt/omp-read-only",
}: let
  libraries = [stdenv.cc.libc stdenv.cc.cc.lib];
  launcher = closureInfo {rootPaths = libraries;};
  vendor = rustPlatform.importCargoLock {lockFile = ../../Cargo.lock;};
  manifest = writeText "Cargo.toml" ''
    [package]
    name = "omp-read-only"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    libc = "0.2"
    serde_json = "1"
  '';
  constraints = writeText "omp-worker-constraints.json" (builtins.toJSON {
    task.maxRecursionDepth = 0;
    tools.approval.task = "deny";
    retry = {
      modelFallback = false;
      fallbackChains = {};
    };
  });
in
  # A standalone deployment supplies a self-contained, read-only runtime tree.
  # Nix hosts can instead bind individual immutable binaries and their closure.
  (runCommand "omp-read-only" {
      nativeBuildInputs = [cargo rustc stdenv.cc];
      WORKER_CONSTRAINTS = constraints;
      WORKER_SUPPLIED_PROFILE = writeText "omp-supplied-only.json" (builtins.toJSON {
        providers.openaiWebsockets = "off";
        retry.enabled = false;
        compaction.enabled = false;
      });
      WORKER_BWRAP = lib.getExe' bubblewrap "bwrap";
      WORKER_SHELL = lib.getExe bash;
      WORKER_OMP = "${runtime}/bin/omp";
      WORKER_AGY = "${runtime}/bin/agy";
      WORKER_BRIDGE = "${runtime}/omp-antigravity-bridge.js";
      WORKER_MODEL = "antigravity/gemini-4-neon";
      WORKER_EFFORTS = "high";
      WORKER_ROOT = "/srv/projects";
      WORKER_SOCKET = "/run/omp-read-only/inference.sock";
      WORKER_PATH = "${runtime}/bin";
      WORKER_CLOSURE = writeText "omp-runtime" "${runtime}\n";
      WORKER_PROFILE = "${runtime}/profile.json";
      WORKER_SETTINGS = "${runtime}/settings.json";
      WORKER_BOOTSTRAP = "${runtime}/bootstrap.json";
      meta.mainProgram = "omp-read-only";
    } ''
      mkdir -p "$out/bin"
      $CC -O2 -Wall -Werror -c ${./filter.c} -o filter.o
      # A host may supply a tool closure from a different Nixpkgs revision.
      # Always mount this launcher's own loader and libraries as well.
      sort -u ${launcher}/store-paths "$WORKER_CLOSURE" > mounts
      export WORKER_CLOSURE="$PWD/mounts"
      ln -s ${./.} src
      cp ${manifest} Cargo.toml
      export CARGO_HOME="$PWD/cargo"
      mkdir -p "$CARGO_HOME"
      cat > "$CARGO_HOME/config.toml" <<EOF
      [source.crates-io]
      replace-with = "vendored"
      [source.vendored]
      directory = "${vendor}"
      EOF
      export RUSTFLAGS="-C link-arg=$PWD/filter.o"
      cargo test --offline --quiet
      # The standalone build must also exercise the scoped-only entry point.
      if [[ -z ''${WORKER_MODELS:-} ]]; then
        WORKER_MODELS=/models.yml WORKER_MODEL=openai-codex/gpt-6.3-astra \
          WORKER_REVIEWER_SOCKET=/run/astra-reviewer.sock WORKER_EFFORTS=low,high \
          cargo test --offline --quiet
      fi
      cargo build --offline --release --quiet
      install -m755 target/release/omp-read-only "$out/bin/"
    '').overrideAttrs (final: _: {
    # Derive this from the final executable, never from the checkout toolchain.
    WORKER_SUPPLIED_CLOSURE =
      if final ? WORKER_MODELS
      then "${closureInfo {rootPaths = libraries ++ [(lib.removeSuffix "/bin/omp" (toString final.WORKER_OMP))];}}/store-paths"
      else writeText "no-supplied-runtime" "";
  })
