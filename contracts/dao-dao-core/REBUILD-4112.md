# Rebuild and verify Phoenix-1 code 4112

The release tag `phoenix-1-4112` points to commit
`339af62b963ddb68df4083d830d718f2ab8fcac7` on `review/v2.7.1`.
The build uses that exact commit so later branch updates and local edits
do not change the input.

## Build from source

Clone this public repository with Git and run the block below from the
repository root. Use a full clone so the release commit is available.
You need a POSIX shell, Git, tar, mktemp, Docker with Linux amd64 support,
and internet access. On Apple Silicon, enable amd64 emulation.
No wallet, signing key, GitHub account, or local Rust installation is required.

The default workspace build omits `phoenix-rotation`. Code 4112 uses this
feature to export `sudo` alongside `migrate`. The commands below build only
`dao-dao-core` using the committed lockfile and CosmWasm Optimizer 0.16.1
for Linux amd64 (Rust 1.81.0 and Binaryen 116).

```sh
(
  set -eu
  commit=339af62b963ddb68df4083d830d718f2ab8fcac7
  git cat-file -e "$commit^{commit}"
  mkdir -p artifacts
  work=$(mktemp -d ./artifacts/rebuild-4112.XXXXXXXX)
  mkdir "$work/code" "$work/out"
  git archive --format=tar "$commit" | tar -xf - -C "$work/code"
  cd "$work"

  docker run --rm --platform linux/amd64 \
    --mount "type=bind,src=$PWD/code,dst=/code,readonly" \
    --mount "type=bind,src=$PWD/out,dst=/out" \
    --workdir /code --entrypoint /bin/sh \
    cosmwasm/optimizer@sha256:b9c92b2900b7ebaab3499203615c1b8589592bc557355ed3432e48851ffde69e -ec '
      CARGO_TARGET_DIR=/target cargo build --locked --release --lib \
        --target wasm32-unknown-unknown -p dao-dao-core@2.7.1 \
        --features phoenix-rotation
      wasm-opt -Os --signext-lowering \
        /target/wasm32-unknown-unknown/release/dao_dao_core.wasm \
        -o /out/dao_dao_core.wasm
      cd /out
      echo "094714ef939b0ce659e69b67a20e5b9c962f19dc8fd474242434d834ce0f910b  dao_dao_core.wasm" | sha256sum -c -
      wc -c dao_dao_core.wasm
    '
  printf 'Verified file %s/out/dao_dao_core.wasm\n' "$work"
)
```

Expect `dao_dao_core.wasm: OK` and **794,810 bytes**. The last line prints
the output path relative to the repository root.

## Check against the chain independently

From the output directory containing the verified Wasm, run this optional
check with curl and Python 3. It compares the local file byte for byte with
[Phoenix-1 code 4112](https://terra-rest.publicnode.com/cosmwasm/wasm/v1/code/4112).

```sh
curl -q --fail --location --silent --show-error \
  https://terra-rest.publicnode.com/cosmwasm/wasm/v1/code/4112 |
python3 -c '
import base64, hashlib, json, pathlib, sys
response = json.load(sys.stdin)
chain = base64.b64decode(response["data"], validate=True)
local = pathlib.Path("dao_dao_core.wasm").read_bytes()
if str(response["code_info"]["code_id"]) != "4112" or chain != local:
    sys.exit("Mismatch with Phoenix-1 code 4112")
print("Byte-for-byte match", hashlib.sha256(local).hexdigest())
'
```
