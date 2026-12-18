{
  lib,
  runCommand,
  rustc,
  stdenv,
  bubblewrap,
  bash,
  writeText,
  runtime ? "/opt/omp-read-only",
}:
# A standalone deployment supplies a self-contained, read-only runtime tree.
# Nix hosts can instead bind individual immutable binaries and their closure.
runCommand "omp-read-only" {
  nativeBuildInputs = [rustc stdenv.cc];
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
  WORKER_CLOSURE = writeText "omp-runtime" "${runtime}\n${stdenv.cc.cc.lib}\n";
  WORKER_PROFILE = "${runtime}/profile.json";
  WORKER_SETTINGS = "${runtime}/settings.json";
  WORKER_BOOTSTRAP = "${runtime}/bootstrap.json";
  meta.mainProgram = "omp-read-only";
} ''
  mkdir -p "$out/bin"
  $CC -O2 -Wall -Werror -c ${./filter.c} -o filter.o
  rustc --crate-name omp_read_only --edition=2021 -O ${./.}/main.rs \
    -C link-arg=filter.o -o "$out/bin/omp-read-only"
''
