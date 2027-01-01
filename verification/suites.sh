# Loaded by ./verify from the repository root. Each suite isolates its environment.
workspace_tests() (
    cargo test --locked --workspace --all-targets
    cargo run --locked --example assembly_order -- --check
)

formal_tools() {
    export AIOS_VERUS="${AIOS_VERUS:-$root/target/proof-verus/verus-x86-linux/verus}"
    export AIOS_TLA_JAR="${AIOS_TLA_JAR:-$root/target/tla2tools.jar}"
    command -v java >/dev/null || { echo 'Java required for TLC. See verification/README.md' >&2; exit 1; }
    [[ -x $AIOS_VERUS && -f $AIOS_TLA_JAR ]] || {
        echo 'Set AIOS_VERUS and AIOS_TLA_JAR. See verification/README.md' >&2
        exit 1
    }
    AIOS_VERUS=$(realpath "$AIOS_VERUS")
    AIOS_TLA_JAR=$(realpath "$AIOS_TLA_JAR")
    if [[ ${AIOS_Z3:-} == */* ]]; then AIOS_Z3=$(realpath "$AIOS_Z3"); fi
}

# The dynamic library's mutation tests build a peer workspace under native/.
formal_workspace() {
    copy_project "$1"
    cd "$1"
}

formal() (
    # Only the read-only quick checks can use the developer's live sources.
    # Mutations run inside a private snapshot, including native/ peer crates.
    local arg
    for arg in "$@"; do
        if [[ $arg == --quick ]]; then
            exec python3 -IB verification/acceptance.py "$root" "$targets" "$@"
        fi
    done
    formal_workspace "$scratch/formal"
    python3 -IB verification/acceptance.py "$root" "$targets" "$@"
)

distributed() (
    echo '==> Standard Profile hosts and independent plugin scaling'
    export PLUGIN_SDK_HOME="$scratch/distributed"
    cargo fetch --locked
    cargo run --locked --bin kernel -- prepare
    python3 -B verification/distributed-profile.py --standard
    python3 -B verification/distributed-profile.py --asymmetric
    python3 -B verification/distributed-profile.py --static
    python3 -B verification/distributed-profile.py --static-plugin
    python3 -B verification/distributed-profile.py --static --transport wss
    python3 -B verification/distributed-profile.py --events
    python3 -B verification/distributed-profile.py --activation
    python3 -B verification/distributed-profile.py --combined
    python3 -B verification/distributed-profile.py --handoff
    python3 -B verification/distributed-profile.py --recovery
)

benchmark() (
    echo '==> Two Rust plugins, 1,000 service calls'
    export PLUGIN_SDK_HOME="$scratch/pressure"
    cargo fetch --locked
    cargo run --locked --bin kernel -- prepare
    python3 -B sdk/interop/tests/backpressure.py --requests 1000
)

# Copy only project files. npm ci can replace node_modules, so it runs in a
# disposable tree. Independent authors also build from a second source path.
copy_project() {
    python3 -IB verification/check_layout.py --snapshot "$1" "${project[@]}"
}

# Work only inside disposable copies. A second validation after a build must
# ignore generated source, retain linker settings and exclude local credentials.
snapshot_check() (
    local copy="$scratch/snapshot-probe"
    export PROBE_DIR="$scratch"
    (
        local src=$PWD
        chmod a-w native
        trap 'chmod u+w "$src/native"' EXIT
        formal_workspace "$scratch/formal-probe"
        [[ $PWD != "$src" ]]
        mkdir native/.rust-negative-probe
        cmp native/dylib/.cargo/config.toml "$src/native/dylib/.cargo/config.toml"
        cmp src/lib.rs "$src/src/lib.rs"
    )
    [[ ! -e native/.rust-negative-probe ]]
    mkdir -p target/custom/fixture sdk/.cargo .venv/lib
    ln -s lib .venv/lib64
    touch .venv/lib/main.rs
    touch target/custom/fixture/main.rs sdk/cordis/.npmrc sdk/.cargo/credentials.toml
    CARGO_TARGET_DIR=target/custom python3 -B verification/check_layout.py
    if CARGO_TARGET_DIR=out ./verify test >"$scratch/target-check" 2>&1; then
        echo "Accepted an in-tree build outside target/" >&2
        exit 1
    fi
    grep -q 'Use CARGO_TARGET_DIR' "$scratch/target-check"
    # Non-hidden cache paths must not carry credentials into a second build.
    local cache
    mkdir tools/local-cache
    touch tools/local-cache/credentials.toml tools/local-cache/npmrc
    for cache in CARGO_HOME npm_config_cache NPM_CONFIG_CACHE; do
        if env "$cache=tools/local-cache" ./verify fetch >"$scratch/cache-check" 2>&1; then exit 1; fi
        grep -Fq "Use $cache under target/ or outside" "$scratch/cache-check"
    done
    ln -s "$PWD/target" "$scratch/linked-tmp"
    for location in target "$scratch/linked-tmp"; do
        if TMPDIR="$location" ./verify fetch >"$scratch/tmp-check" 2>&1; then exit 1; fi
        grep -Fq 'Set TMPDIR outside the source tree' "$scratch/tmp-check"
    done
    copy_project "$copy"
    [[ ! -e $copy/tools/local-cache ]]
    rm -- tools/local-cache/credentials.toml tools/local-cache/npmrc
    rmdir tools/local-cache
    cmp native/dylib/.cargo/config.toml "$copy/native/dylib/.cargo/config.toml"
    [[ ! -e $copy/target && ! -e $copy/sdk/cordis/.npmrc && ! -e $copy/sdk/.cargo/credentials.toml ]]
    rm -- target/custom/fixture/main.rs sdk/cordis/.npmrc sdk/.cargo/credentials.toml

    cd "$copy"
    # Only the documented plugin artifacts in dist are generated files.
    mkdir -p dist/probe
    touch dist/probe/plugin.json dist/probe/probe.so dist/probe/main.rs
    if ./verify test >"$scratch/dist-entry" 2>&1; then exit 1; fi
    grep -Fq 'dist/probe/main.rs' "$scratch/dist-entry"
    rm -- dist/probe/main.rs
    mkdir .extra
    touch .extra/main.rs
    if ./verify test >"$scratch/extra" 2>&1; then exit 1; fi
    grep -Fq '.extra/main.rs' "$scratch/extra"
    rm -- .extra/main.rs
    python3 -IB verification/check_layout.py
    touch build.rs
    if copy_project "$scratch/unknown-tree" >"$scratch/unknown-input" 2>&1; then exit 1; fi
    grep -Fq 'unclassified project input: build.rs' "$scratch/unknown-input"
    [[ ! -e $scratch/unknown-tree ]]
    rm -- build.rs
    local fixture
    # A partial optional workspace must never produce a successful source snapshot.
    if [[ ! -e adapter ]]; then
        mkdir adapter
        touch adapter/Cargo.lock
        if copy_project "$scratch/incomplete-adapter" >"$scratch/adapter-layout" 2>&1; then exit 1; fi
        grep -Fq 'adapter/Cargo.toml' "$scratch/adapter-layout"
        rm -- adapter/Cargo.lock
        rmdir adapter
    else
        for fixture in adapter/ecosystems/claude-code/tests/fixtures/*/.claude-plugin/plugin.json; do
            cmp "$fixture" "$root/$fixture"
        done
    fi
    # Neither interpreter may run a redirected bootstrap file.
    local script
    for script in verification/suites.sh verification/check_layout.py; do
        mv "$script" "$scratch/original"
        if [[ $script == *.sh ]]; then
            printf '%s\n' 'touch "$PROBE_DIR/followed"' > "$scratch/link-probe"
        else
            printf 'raise SystemExit(0)\n' > "$scratch/link-probe"
        fi
        ln -s "$scratch/link-probe" "$script"
        if ./verify test >"$scratch/bootstrap" 2>&1; then exit 1; fi
        grep -Fq "Expected a regular local file: $script" "$scratch/bootstrap"
        [[ ! -e $scratch/followed ]]
        unlink "$script"
        mv "$scratch/original" "$script"
    done
    mv verification "$scratch/scripts"
    ln -s "$scratch/scripts" verification
    if ./verify source >"$scratch/bootstrap" 2>&1; then exit 1; fi
    grep -q 'Expected a local verification directory' "$scratch/bootstrap"
    unlink verification
    mv "$scratch/scripts" verification

    # A redirected host source must be rejected before the first Cargo command.
    mkdir "$scratch/stop-bin"
    printf '%s\n' '#!/bin/sh' 'printf "%s" "$CARGO_HOME" > "$PROBE_DIR/cargo-started"' 'exit 99' > "$scratch/stop-bin/cargo"
    chmod +x "$scratch/stop-bin/cargo"
    for path in host/src/main.rs host/src; do
        mv "$path" "$scratch/host-input"
        ln -s "$scratch/host-input" "$path"
        if PATH="$scratch/stop-bin:$PATH" ./verify build >"$scratch/linked-host" 2>&1; then exit 1; fi
        grep -Fq "unexpected source symlink: $path" "$scratch/linked-host"
        [[ ! -e $scratch/cargo-started ]]
        unlink "$path"
        mv "$scratch/host-input" "$path"
    done
    if CARGO_HOME=target/relative PATH="$scratch/stop-bin:$PATH" ./verify fetch >"$scratch/home-check" 2>&1; then
        exit 1
    fi
    [[ $(cat "$scratch/cargo-started") == "$PWD/target/relative" ]]

    # Reject a linked source file before Cargo reads the unpacked project.
    mv sdk/src/lib.rs "$scratch/external.rs"
    ln -s "$scratch/external.rs" sdk/src/lib.rs
    if ./verify test >"$scratch/linked-file" 2>&1; then exit 1; fi
    grep -q 'unexpected source symlink: sdk/src/lib.rs' "$scratch/linked-file"
    unlink sdk/src/lib.rs
    mv "$scratch/external.rs" sdk/src/lib.rs

    # The unpacked tree and the index-backed tree both reject directory links.
    mv sdk/src "$scratch/external"
    ln -s "$scratch/external" sdk/src
    if copy_project "$scratch/invalid-copy" >"$scratch/symlink-check" 2>&1; then
        echo "Accepted an external source directory" >&2
        exit 1
    fi
    grep -q 'unexpected source symlink' "$scratch/symlink-check"
    if command -v git >/dev/null; then
        unlink sdk/src
        mv "$scratch/external" sdk/src
        local git_var
        for git_var in "${!GIT_@}"; do unset "$git_var"; done
        export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
        git init -q --template=
        git config --local core.hooksPath /dev/null
        git config --local tar.umask 0100
        git config --local core.filemode true
        git config --local core.excludesFile /dev/null
        git config --local user.name Verification
        git config --local user.email verification@example.invalid
        local optional_doc
        optional_doc=$(mktemp docs/optional.XXXXXXXX.md)
        git add -- .
        git commit -qm 'source archive fixture'
        mkdir -p .venv/lib .unexpected
        ln -s lib .venv/lib64
        touch .venv/lib/main.rs .unexpected/main.rs
        if python3 -IB verification/check_layout.py >"$scratch/hidden" 2>&1; then exit 1; fi
        grep -Fq '.unexpected/main.rs' "$scratch/hidden"
        rm -- .unexpected/main.rs
        python3 -IB verification/check_layout.py
        # An unstaged deletion is fine for a layout check. Substituted paths are not.
        mv "$optional_doc" "$scratch/deleted-doc"
        python3 -IB verification/check_layout.py
        ln -s "$scratch/missing-doc" "$optional_doc"
        if python3 -IB verification/check_layout.py >"$scratch/link-doc" 2>&1; then exit 1; fi
        grep -Fq 'unexpected source symlink' "$scratch/link-doc"
        unlink "$optional_doc"
        mv "$scratch/deleted-doc" "$optional_doc"
        mv docs "$scratch/doc-dir"
        ln -s "$scratch/missing-dir" docs
        if python3 -IB verification/check_layout.py >"$scratch/link-dir" 2>&1; then exit 1; fi
        grep -Fq 'unexpected source symlink' "$scratch/link-dir"
        unlink docs
        mv "$scratch/doc-dir" docs
        mkdir -p target
        printf 'untouched' > "$scratch/sentinel"
        ln -s "$scratch/sentinel" target/kernel-source.tar
        ./verify source > "$scratch/receipt"
        [[ $(head -1 "$scratch/receipt") == "$(git rev-parse HEAD)" &&
           $(cat "$scratch/sentinel") == untouched && ! -L target/kernel-source.tar ]]
        tail -1 "$scratch/receipt" | sha256sum -c -
        tar -xOf target/kernel-source.tar kernel/sdk/src/lib.rs | cmp - sdk/src/lib.rs
        mkdir "$scratch/unpacked"
        (umask 022; tar -xf target/kernel-source.tar -C "$scratch/unpacked")
        [[ $(stat -c %a "$scratch/unpacked/kernel/verify") == 755 ]]
        (cd "$scratch/unpacked/kernel"; ./verify --help >/dev/null; python3 -IB verification/check_layout.py)
        (
            cd "$scratch/unpacked/kernel"
            rm -- "$scratch/cargo-started"
            export PATH="$scratch/stop-bin:$PATH"
            mv tests/extension_contract.rs "$scratch/missing-test"
            if ./verify test >"$scratch/incomplete-test" 2>&1; then exit 1; fi
            grep -Fq 'missing project input: tests/extension_contract.rs' "$scratch/incomplete-test"
            mv "$scratch/missing-test" tests/extension_contract.rs
            mkdir -p "$scratch/other/.cargo" "$scratch/other/build/tmp"
            for file in config config.toml; do
                cfg="$scratch/other/.cargo/$file"
                printf '[build]\ntarget = "%s"\n' "$(rustc -vV | sed -n 's/^host: //p')" > "$cfg"
                if TMPDIR="$scratch/other/build/tmp" ./verify dylib >"$scratch/ancestor" 2>&1; then exit 1; fi
                grep -Fq 'Set TMPDIR outside the Cargo project' "$scratch/ancestor"
                rm -- "$cfg"
            done
            if CARGO_TARGET_DIR=.. ./verify build >"$scratch/parent" 2>&1; then exit 1; fi
            grep -Fq 'separate from the source' "$scratch/parent"
            mkdir "$scratch/elsewhere"
            ln -s "$scratch/elsewhere" target
            if env -u CARGO_TARGET_DIR ./verify build >"$scratch/default-target" 2>&1; then exit 1; fi
            grep -Fq 'Redirected build directory: target' "$scratch/default-target"
            for alias in target target/ "$PWD/target/sub"; do
                if CARGO_TARGET_DIR="$alias" ./verify build >"$scratch/output-check" 2>&1; then exit 1; fi
                grep -Fq 'Redirected build directory: target' "$scratch/output-check"
            done
            unlink target
            CARGO_BUILD_TARGET=$(rustc -vV | sed -n 's/^host: //p')
            export CARGO_BUILD_TARGET
            for child in kernel dylib-build dylib-build/release dylib-build/portable-v2/release \
                    verify-build/root/debug/deps/file "verify-build/root/$CARGO_BUILD_TARGET/debug/deps"; do
                mkdir -p "$(dirname "$scratch/elsewhere/$child")"
                ln -s "$PWD" "$scratch/elsewhere/$child"
                if CARGO_TARGET_DIR="$scratch/elsewhere" ./verify build >"$scratch/link" 2>&1; then exit 1; fi
                grep -Fq "Redirected build directory: $child" "$scratch/link"
                unlink "$scratch/elsewhere/$child"
            done
            [[ ! -e $scratch/cargo-started ]]
            # npm's normal executable links are not part of the Rust output tree.
            mkdir -p target/npm/_npx/bin
            ln -s "$scratch/stop-bin/cargo" target/npm/_npx/bin/node
            if CARGO_TARGET_DIR=target npm_config_cache=target/npm ./verify build >"$scratch/npm-check" 2>&1; then exit 1; fi
            [[ -f $scratch/cargo-started ]]
        )
        if CARGO_BUILD_BUILD_DIR="$scratch/separate" ./verify test >"$scratch/build-dir" 2>&1; then exit 1; fi
        grep -Fq 'without a separate build.build-dir' "$scratch/build-dir"
        # Local replacement refs must not change the tree identified in the receipt.
        local original alternate
        original=$(git rev-parse HEAD)
        printf '\nFixture revision\n' >> README.md
        git commit -qm 'distinct snapshot' -- README.md
        alternate=$(git rev-parse HEAD)
        git replace "$alternate" "$original"
        ./verify source > "$scratch/receipt"
        [[ $(head -1 "$scratch/receipt") == "$alternate" &&
           $(git get-tar-commit-id < target/kernel-source.tar) == "$alternate" ]]
        tar -xOf target/kernel-source.tar kernel/README.md | cmp - README.md
        git replace -d "$alternate" >/dev/null
        # Exercise source export with and without the optional workspace. Only
        # build a manifest fixture in this disposable Git repo, never compile it.
        if [[ ! -d adapter ]]; then
            python3 -IB - <<'PY'
from pathlib import Path
from runpy import run_path
for name in run_path("verification/check_layout.py")["ADAPTER_INPUTS"]:
    path = Path(name)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(name + "\n")
PY
            # Files present only on disk must not affect the archive of HEAD.
            ./verify source >"$scratch/untracked-adapter"
            cmp "$scratch/receipt" "$scratch/untracked-adapter"
            git add -f -- adapter
            git commit -qm 'include optional adapter inputs'
        fi
        ./verify source >"$scratch/receipt"
        for fixture in adapter/Cargo.lock adapter/ecosystems/claude-code/tests/fixtures/*/.claude-plugin/plugin.json; do
            tar -xOf target/kernel-source.tar "kernel/$fixture" | cmp - "$fixture"
        done
        # The optional workspace is all-or-nothing in an exported Git tree too.
        # Test in a separate clone so $receipt continues to name the full archive.
        git clone -q --no-local . "$scratch/optional-adapter-repo"
        (
            cd "$scratch/optional-adapter-repo"
            git config --local user.name Verification
            git config --local user.email verification@example.invalid
            git config --local core.hooksPath /dev/null
            if git ls-files --error-unmatch adapter/Cargo.toml >/dev/null 2>&1; then
                fixture=adapter/ecosystems/claude-code/tests/fixtures/dice-tool/.claude-plugin/plugin.json
                git rm -q -- "$fixture"
                git commit -qm 'omit one adapter hidden fixture'
                if python3 -IB verification/check_layout.py >"$scratch/missing-adapter-fixture" 2>&1; then exit 1; fi
                grep -Fq "missing project input: $fixture" "$scratch/missing-adapter-fixture"
                if ./verify source >"$scratch/missing-adapter-fixture-source" 2>&1; then exit 1; fi
                grep -Fq "missing project input: $fixture" "$scratch/missing-adapter-fixture-source"
                git reset -q --hard HEAD~1

                git rm -q -r -- adapter
                git commit -qm 'omit optional adapter'
            fi
            python3 -IB verification/check_layout.py
            ./verify source >"$scratch/no-adapter-receipt"
            if tar -tf target/kernel-source.tar | grep -q '^kernel/adapter/'; then exit 1; fi
            mkdir "$scratch/no-adapter-unpacked"
            tar -xf target/kernel-source.tar -C "$scratch/no-adapter-unpacked"
            (cd "$scratch/no-adapter-unpacked/kernel" && python3 -IB verification/check_layout.py)

            # An untracked partial workspace breaks local layout checks, and a
            # committed partial workspace cannot pass source export either.
            mkdir adapter
            printf 'version = 3\n' > adapter/Cargo.lock
            if python3 -IB verification/check_layout.py >"$scratch/partial-adapter" 2>&1; then exit 1; fi
            grep -Fq 'missing project input: adapter/Cargo.toml' "$scratch/partial-adapter"
            git add -f adapter/Cargo.lock
            git commit -qm 'partial optional adapter'
            if python3 -IB verification/check_layout.py >"$scratch/partial-adapter-index" 2>&1; then exit 1; fi
            grep -Fq 'missing project input: adapter/Cargo.toml' "$scratch/partial-adapter-index"
            if ./verify source >"$scratch/partial-adapter-source" 2>&1; then exit 1; fi
            grep -Fq 'missing project input: adapter/Cargo.toml' "$scratch/partial-adapter-source"
        )
        mkdir -p examples/extra
        touch examples/extra/main.rs
        git add examples/extra/main.rs
        git commit -qm 'forbidden second entry'
        if ./verify source >"$scratch/extra-main" 2>&1; then exit 1; fi
        grep -Fq 'examples/extra/main.rs' "$scratch/extra-main"
        tail -1 "$scratch/receipt" | sha256sum -c -
        git rm -q examples/extra/main.rs
        # Validate the commit, even when omitted inputs are present locally.
        local omitted
        for omitted in verification/suites.sh verification/inputs.toml sdk/Cargo.toml native/dylib/Cargo.lock \
                sdk/interop/tests/discovery.py examples/dynamic-assembly/commands.txt \
                bridge/go/go.mod docs/ctx-sdk/developer.html \
                verification/concurrency/cordis-sdk/package-lock.json; do
            git rm -q --cached "$omitted"
            git commit -qm "omit $omitted"
            if ./verify source >"$scratch/untracked" 2>&1; then exit 1; fi
            grep -Fq "missing project input: $omitted" "$scratch/untracked"
            tail -1 "$scratch/receipt" | sha256sum -c -
            git add "$omitted"
        done
        git commit -qm 'restore verification inputs'
        mkdir -p .git/info
        echo 'sdk/src/lib.rs export-ignore' > .git/info/attributes
        if ./verify source >"$scratch/incomplete" 2>&1; then exit 1; fi
        grep -q 'missing archive entry' "$scratch/incomplete"
        rm -- .git/info/attributes
        # A new top-level build input must never disappear from a successful export.
        mkdir extra
        touch extra/required.rs
        git add extra/required.rs
        git commit -qm 'new build input'
        if ./verify source >"$scratch/unknown" 2>&1; then exit 1; fi
        grep -Fq 'unclassified project input: extra/required.rs' "$scratch/unknown"
        if copy_project "$scratch/no-partial" >"$scratch/unknown-copy" 2>&1; then exit 1; fi
        grep -Fq 'unclassified project input: extra/required.rs' "$scratch/unknown-copy"
        tail -1 "$scratch/receipt" | sha256sum -c -
        git rm -q extra/required.rs
        # The snapshot starts at 0755. A restrictive umask would leave group
        # and other execute bits intact if chmod's user classes were omitted.
        chmod a-x verify
        git add --chmod=-x verify
        git commit -qm 'non-executable entry'
        if bash verify source >"$scratch/mode-check" 2>&1; then exit 1; fi
        grep -q 'expected executable verify' "$scratch/mode-check"
        tail -1 "$scratch/receipt" | sha256sum -c -
        chmod a+x verify
        git add --chmod=+x verify
        ln -s lib.rs sdk/src/symlink.rs
        git add sdk/src/symlink.rs
        git commit -qm 'symlink in the committed tree'
        git config --local core.symlinks false
        unlink sdk/src/symlink.rs
        git checkout-index -- sdk/src/symlink.rs
        [[ ! -L sdk/src/symlink.rs && -f sdk/src/symlink.rs ]]
        if ./verify source >"$scratch/invalid-tree" 2>&1; then exit 1; fi
        grep -q 'not a regular Git file' "$scratch/invalid-tree"
        tail -1 "$scratch/receipt" | sha256sum -c -
        git rm -q sdk/src/symlink.rs
        mv sdk/src "$scratch/external"
        ln -s "$scratch/external" sdk/src
        if copy_project "$scratch/stale-index" >"$scratch/index-check" 2>&1; then
            echo "Read a tracked path through a substituted directory" >&2
            exit 1
        fi
        grep -q 'NotADirectoryError' "$scratch/index-check"
        [[ ! -e $scratch/stale-index/sdk/src/lib.rs ]]
    fi
)

npm_ci() {
    local flags=()
    if [[ ${VERIFY_OFFLINE:-0} == 1 ]]; then flags+=(--offline); fi
    npm ci "${flags[@]}" --include=dev --ignore-scripts --no-audit --no-fund --no-update-notifier "$@"
}

# Use the extracted archive, or the standalone source copy on hosts without Git.
offline_recipient() (
    echo '==> Offline build and hot swap without a Git checkout'
    if command -v git >/dev/null; then cd "$scratch/unpacked/kernel"; fi
    [[ ! -e .git ]]
    cargo fetch --locked
    export CARGO_TARGET_DIR="$scratch/recipient" VERIFY_OFFLINE=1 CARGO_NET_OFFLINE=true
    ./verify build
    PLUGIN_SDK_HOME="$CARGO_TARGET_DIR/kernel" python3 -B sdk/interop/tests/dynamic_assembly.py
)

fetch_dependencies() (
    for manifest in Cargo.toml sdk/consumer/Cargo.toml sdk/interop/*/Cargo.toml \
            native/Cargo.toml native/dylib/Cargo.toml bridge/Cargo.toml bridge/compat5/Cargo.toml \
            verification/{concurrency,native-composition}/Cargo.toml; do
        cargo fetch --locked --manifest-path "$manifest"
    done
    copy_project "$scratch/deps"
    cd "$scratch/deps"
    node_dependencies
    npm_ci --prefix verification/concurrency/cordis-sdk
    if [[ -f adapter/Cargo.toml ]]; then
        cargo fetch --locked --manifest-path adapter/Cargo.toml
        adapter_dependencies
    fi
)

node_runtime() {
    export PLUGIN_SDK_NODE
    PLUGIN_SDK_NODE=$(command -v "${PLUGIN_SDK_NODE:-node}")
    "$PLUGIN_SDK_NODE" -e 'if (+process.versions.node.split(".")[0] !== 24) throw Error("Use Node 24")'
    export PATH="$(dirname "$PLUGIN_SDK_NODE"):$PATH"
}

node_dependencies() {
    node_runtime
    npm_ci --prefix sdk/cordis
}

adapter_dependencies() {
    # The mirror fixture resolves the DSH release next to the source copy.
    "$PLUGIN_SDK_NODE" -e '
        const [major, minor, patch] = process.versions.node.split(".").map(Number)
        if (major !== 24 || minor < 22 || (minor === 22 && patch < 3)) {
            throw Error("The adapter requires Node.js 24.22.3 or a newer 24.x release")
        }'
    local js="$scratch/dsh-releases/0.3.0-rc.4"
    mkdir -p "$js"
    cp verification/adapter-env/package{,-lock}.json "$js/"
    npm_ci --prefix "$js"
    export AIOS_NODE="$PLUGIN_SDK_NODE" AIOS_DSH_ROOT="$js" AIOS_OPENCLAW_ROOT="$js"
}

adapter_checks() (
    [[ -f adapter/Cargo.toml ]] || { echo 'No adapter workspace in this source tree' >&2; exit 1; }
    echo '==> Adapter workspace: interop, DSH, OpenClaw and Claude Code'
    unset DEEPSEEK_API_KEY OPENAI_API_KEY ANTHROPIC_API_KEY
    copy_project "$scratch/adapter-source"
    cd "$scratch/adapter-source"
    export CARGO_TARGET_DIR="$targets/adapter"
    local manifest=adapter/Cargo.toml
    node_runtime
    adapter_dependencies
    cargo fmt --manifest-path "$manifest" --all --check
    cargo clippy --manifest-path "$manifest" --locked --workspace --all-targets -- -D warnings
    cargo test --manifest-path "$manifest" --locked --workspace --all-targets --no-fail-fast
    # Run only this slow scripted case. Other ignored cases require a paid model account.
    cargo test --manifest-path "$manifest" --locked -p unified-adapter-dsh --test sdk-minimal-tool-bash \
        -- --ignored --exact scripted_bash_callback_exceeds_thirty_seconds | tee "$scratch/slow-case"
    grep -Fq 'test result: ok. 1 passed;' "$scratch/slow-case"
    "$AIOS_NODE" --test adapter/interop/node/test/*.test.mjs adapter/ecosystems/dsh/tests/fixtures/*.test.mjs
)

cordis() (
    echo '==> Cordis reference, TypeScript and bridge'
    export AIOS_DSH_ROOT="$PWD/verification/concurrency/cordis-sdk"
    export NODE_PATH="$AIOS_DSH_ROOT/node_modules"
    npm_ci --prefix "$AIOS_DSH_ROOT"
    "$PLUGIN_SDK_NODE" "$NODE_PATH/typescript/bin/tsc" \
        --noEmit --target es2024 --lib es2024,dom --strict --module NodeNext \
        --moduleResolution NodeNext --types node --typeRoots "$NODE_PATH/@types" sdk/cordis/tests/types.mts
    cargo build --locked --manifest-path sdk/Cargo.toml --all-features --examples
    "$PLUGIN_SDK_NODE" --test sdk/cordis/tests/*.test.mjs \
        verification/concurrency/cordis-sdk/*.test.mjs verification/concurrency/*.test.mjs
    "$PLUGIN_SDK_NODE" sdk/cordis/examples/roundtrip.mjs "$CARGO_TARGET_DIR/debug/examples/cordis_bridge"
    "$PLUGIN_SDK_NODE" sdk/cordis/examples/burst.mjs "$CARGO_TARGET_DIR/debug/examples/cordis_load" "$AIOS_DSH_ROOT"
    sh bridge/verification/check.sh --dsh
)

unpack() {
    cd "$1"
    sha256sum --check "$2"
    unzip -q plugin-sdk-*.zip
    cd plugin-sdk-*/
    sha256sum --quiet --check SHA256SUMS
    # Reproducible archives have fixed mtimes. A shared target can link
    # an old kernel into this package even when its sources have changed.
    export CARGO_TARGET_DIR="$1/target"
}

packages() (
    echo '==> Source and offline SDK packages'
    local fixtures="$PWD/verification/concurrency/cordis-sdk"
    python3 -B verification/package-sdk.py "$scratch/rust-src" --source-only --with-dylib > "$scratch/rust.sha256"
    (
        unpack "$scratch/rust-src" "$scratch/rust.sha256"
        # Resolve the nested manifest too. Root metadata does not check its dev-dependencies.
        cargo metadata --locked --format-version 1 --manifest-path bridge/Cargo.toml >/dev/null
        cargo metadata --locked --format-version 1 --manifest-path bridge/plugins/discovery-kubernetes/Cargo.toml >/dev/null
        test -f bridge/plugins/discovery-static/src/lib.rs
    )
    python3 -B verification/package-sdk.py "$scratch/native-src" --source-only --with-bridge --with-dylib > "$scratch/native.sha256"
    (
        unpack "$scratch/native-src" "$scratch/native.sha256"
        test ! -e bridge/compat5
        test -f bridge/cordis/values.mjs
        test -f bridge/tests/support/worker.rs
        test -f bridge/tests/support/reference_network.rs
        test -f bridge/python/references.py
        test -f bridge/go/references.go
        test -f bridge/swift/References.swift
        test -f bridge/verification/references.sh
        cargo metadata --locked --format-version 1 --manifest-path bridge/Cargo.toml >/dev/null
    )
    python3 -B verification/package-sdk.py "$scratch/kernel-src" --source-only --with-compat5 --with-dylib > "$scratch/kernel.sha256"
    (
        unpack "$scratch/kernel-src" "$scratch/kernel.sha256"
        cargo run --locked -- --help
    )
    cargo fetch --manifest-path sdk/Cargo.toml --locked
    python3 -B verification/package-sdk.py "$scratch/offline" > "$scratch/sdk.sha256"
    unpack "$scratch/offline" "$scratch/sdk.sha256"
    CARGO_HOME="$scratch/consumer-home" cargo run --offline --locked --manifest-path sdk/consumer/Cargo.toml
    CARGO_HOME="$scratch/peer-home" cargo test --offline --locked --manifest-path sdk/Cargo.toml --test peer_cycle
    "$PLUGIN_SDK_NODE" --test sdk/cordis/tests/*.test.mjs
    local bundle=$PWD
    mkdir "$scratch/consumer"
    cd "$scratch/consumer"
    printf '%s\n' '{"name":"plugin-sdk-install-check","private":true,"type":"module"}' > package.json
    npm install --offline --cache "$scratch/npm-cache" --install-links --ignore-scripts --no-fund --no-audit \
        "$bundle/sdk/cordis/node_modules/@standard-schema/spec" \
        "$bundle/sdk/cordis/node_modules/@deepseek-ai/cosmokit" \
        "$bundle/sdk/cordis/node_modules/@deepseek-ai/cordis" \
        "$bundle/sdk/cordis/node_modules/@deepseek-ai/cordis-plugin-timer" \
        "$bundle"/plugin-sdk-cordis-*.tgz
    "$PLUGIN_SDK_NODE" --input-type=module -e '
        import assert from "node:assert/strict"
        import {Context} from "@deepseek-ai/cordis"
        import {Context as Native, createHost} from "@plugin-sdk/cordis"
        assert.equal(Native, Context)
        const host = createHost()
        assert(Context.is(host.ctx))
        await host.close()'
    AIOS_CORDIS_CONSUMER="$PWD" AIOS_DSH_ROOT="$fixtures" \
        "$PLUGIN_SDK_NODE" --test "$fixtures/exports.test.mjs"
)

native_checks() (
    echo '==> Native loaders, scheduling and composition'
    export CARGO_TARGET_DIR="$targets/native-test"
    cargo fmt --all --manifest-path native/Cargo.toml --check
    rustfmt --edition 2024 --check native/tests/fixtures/lifecycle.rs
    cargo clippy --locked --manifest-path native/Cargo.toml --workspace --all-targets -- -D warnings
    cargo test --locked --manifest-path native/Cargo.toml --workspace --all-targets
    local manifest=verification/concurrency/Cargo.toml
    cargo fmt --all --manifest-path "$manifest" --check
    cargo clippy --locked --manifest-path "$manifest" --all-targets --all-features -- -D warnings
    cargo test --locked --manifest-path "$manifest" --all-features --test sdk_manifest
    cargo test --locked --manifest-path "$manifest" --all-features --test residency async_queue_recovers
    (
        cd native/dylib
        export CARGO_TARGET_DIR="$targets/dylib-test"
        cargo fmt --all --check
        cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
        cargo test --locked --workspace --all-features -- --test-threads=1
        AIOS_DYLIB_LANES=2 cargo test --locked --all-features --test scale -- --test-threads=1
    )
    manifest=verification/native-composition/Cargo.toml
    cargo fmt --all --manifest-path "$manifest" --check
    cargo clippy --locked --manifest-path "$manifest" --workspace --all-targets --all-features -- -D warnings
    cargo test --locked --manifest-path "$manifest" --workspace --all-features
)

check() (
    echo '==> Rust workspace and public SDK'
    cargo fmt --all --check
    cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
    cargo run --locked -- --help
    cargo test --locked -p kernel --all-targets
    workspace_tests
    cargo test --locked --workspace --all-targets --all-features
    cargo test --locked --workspace --all-features --doc
    cargo fmt --manifest-path sdk/consumer/Cargo.toml --all --check
    cargo test --locked -p plugin-sdk
    cargo test --locked -p plugin-sdk --all-features
    cargo run --locked --manifest-path sdk/consumer/Cargo.toml
    cargo run --locked --manifest-path sdk/consumer/Cargo.toml -- --manifest
    native_checks
    copy_project "$scratch/check"
    cd "$scratch/check"
    printf '[user]\n  name = External\n' > "$scratch/config-before"
    cp "$scratch/config-before" "$scratch/user-config"
    GIT_CONFIG="$scratch/user-config" snapshot_check
    cmp "$scratch/config-before" "$scratch/user-config"
    export CARGO_TARGET_DIR="$targets/sdk-test"
    node_dependencies
    if VERIFY_OFFLINE=1 NPM_CONFIG_OFFLINE=false npm_ci --prefix "$scratch/snapshot-probe/sdk/cordis" \
            --cache "$scratch/empty-cache" --registry=http://127.0.0.1:1 --fetch-retries=0 >"$scratch/offline-check" 2>&1; then
        exit 1
    fi
    grep -Eq 'ENOTCACHED|only-if-cached' "$scratch/offline-check"
    if [[ -f adapter/Cargo.toml ]]; then adapter_checks; fi
    offline_recipient
    cordis
    packages
)

delivery() (
    echo '==> Independently built plugin delivery'
    local author="$scratch/independent team"
    copy_project "$author"
    export PLUGIN_SDK_HOME="$scratch/integrator"
    cargo run --locked --bin kernel -- prepare
    (
        cd "$author"
        if command -v gcc-12 >/dev/null; then
            mkdir "$scratch/author-bin"
            ln -s "$(command -v gcc-12)" "$scratch/author-bin/cc"
            export PATH="$scratch/author-bin:$PATH"
        fi
        PLUGIN_SDK_HOME="$author/runtime-team" PLUGIN_SDK_TARGET="$scratch/other-target" \
            CARGO_TARGET_DIR="$scratch/author-build" cargo run --locked --bin kernel -- prepare
    )
    python3 -B sdk/interop/tests/delivery.py --author-root "$author" --author-sdk "$author/runtime-team"
)

interop() (
    echo '==> Plugin hosts and dynamic replacement'
    copy_project "$scratch/interop"
    cd "$scratch/interop"
    if [[ $# -gt 0 ]]; then
        node_dependencies
    fi
    for manifest in host/Cargo.toml sdk/interop/*/Cargo.toml; do
        cargo fmt --manifest-path "$manifest" --check
    done
    rustfmt --edition 2024 --check examples/dynamic-assembly/*.rs
    cargo fetch --locked --manifest-path host/Cargo.toml
    cargo run --locked --offline --manifest-path sdk/interop/basic/Cargo.toml --example builtin
    python3 -B tools/check_dylib.py "$@"
    CARGO_TARGET_DIR="$targets/resident-compat" python3 -B sdk/interop/tests/project_name.py --resident
    cargo test --locked --offline --manifest-path sdk/interop/unit-guard/Cargo.toml --test portable
    CARGO_TARGET_DIR="$targets/ctx-surface" python3 -B sdk/interop/tests/context_surface.py
    for example in unit-a unit-b unit-b2 unit-flow unit-guard; do
        cargo check --locked --offline --all-targets --manifest-path "sdk/interop/$example/Cargo.toml"
    done
    RUSTFLAGS="-Cprefer-dynamic" CARGO_TARGET_DIR="$targets/dylib-lint" \
        cargo clippy --release --locked --manifest-path host/Cargo.toml --all-targets --all-features -- -D warnings
    delivery
)
