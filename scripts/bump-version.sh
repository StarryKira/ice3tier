#!/usr/bin/env bash
# 改整个项目的版本号：节点、controller、命令行、WebUI 和桌面程序用同一个版本。
#
#   scripts/bump-version.sh <新版本>      例如 scripts/bump-version.sh 0.1.1
#   scripts/bump-version.sh --check       只检查各处的版本是不是一致（CI 用）
#
# 每次迭代升一个小版本，只动最后一位（0.1.1、0.1.2……），并在 CHANGELOG.md 最上面加一节（`## <版本> (<日期>)`），
# 用几行说明这一版对使用的人有什么变化。
set -euo pipefail
cd "$(dirname "$0")/.."

workspace_version() { sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml; }
web_version() { sed -n 's/^  "version": "\(.*\)",$/\1/p' web/package.json; }
# fuzz/ 自成一个 workspace，有自己的 Cargo.lock：里面本项目各个包（i3t-fuzz 自己除外）记着的版本，去重。
fuzz_versions() { awk '/^name = "i3t-/ && !/"i3t-fuzz"/ { getline; print }' fuzz/Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p' | sort -u; }
# desktop/ 也自成一个 workspace：桌面程序自己的版本（[package] 里第一个 version），和它的 Cargo.lock 里本项目各个包的版本。
desktop_version() { sed -n '0,/^version = /s/^version = "\(.*\)"$/\1/p' desktop/Cargo.toml; }
desktop_versions() { awk '/^name = "i3t-/ { getline; print }' desktop/Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p' | sort -u; }

if [[ ${1:-} == --check ]]; then
    cargo_v=$(workspace_version); web_v=$(web_version)
    not_inherited=$(grep -L '^version.workspace = true$' crates/*/Cargo.toml bins/*/Cargo.toml || true)
    status=0
    [[ $cargo_v == "$web_v" ]] || { echo "版本不一致：Cargo.toml 是 $cargo_v，web/package.json 是 $web_v" >&2; status=1; }
    [[ -z $not_inherited ]] || { echo "下面这些 crate 没有用工作区的版本（应该写 version.workspace = true）：" >&2; echo "$not_inherited" >&2; status=1; }
    grep -q "^## $cargo_v " CHANGELOG.md || { echo "CHANGELOG.md 里没有 $cargo_v 这一节" >&2; status=1; }
    [[ $(fuzz_versions) == "$cargo_v" ]] || { echo "fuzz/Cargo.lock 里的版本没有跟上 $cargo_v：$(fuzz_versions | tr '\n' ' ')" >&2; status=1; }
    [[ $(desktop_version) == "$cargo_v" ]] || { echo "desktop/Cargo.toml 的版本是 $(desktop_version)，不是 $cargo_v" >&2; status=1; }
    [[ $(desktop_versions) == "$cargo_v" ]] || { echo "desktop/Cargo.lock 里的版本没有跟上 $cargo_v：$(desktop_versions | tr '\n' ' ')" >&2; status=1; }
    [[ $status == 0 ]] && echo "版本 $cargo_v，各处一致"
    exit $status
fi

new=${1:?用法：scripts/bump-version.sh <新版本> | --check}
[[ $new =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "版本号要写成 1.2.3 或 1.2.3-rc.1 这样：$new" >&2; exit 1; }
old=$(workspace_version)
sed -i "/^\[workspace.package\]/,/^\[/s/^version = \".*\"$/version = \"$new\"/" Cargo.toml
sed -i "s/^  \"version\": \".*\",$/  \"version\": \"$new\",/" web/package.json
sed -i "0,/^version = /s/^version = \".*\"$/version = \"$new\"/" desktop/Cargo.toml
# 让 Cargo.lock 里本项目各个包的版本跟上；fuzz/ 的那一份也是。
cargo update --workspace --quiet
cargo update --manifest-path fuzz/Cargo.toml --workspace --quiet
cargo update --manifest-path desktop/Cargo.toml --workspace --quiet
echo "版本从 $old 改成了 $new。"
grep -q "^## $new " CHANGELOG.md || echo "记得在 CHANGELOG.md 最上面加一节：## $new ($(date +%F))"
