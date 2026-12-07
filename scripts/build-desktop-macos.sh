#!/bin/sh
# 在 macOS 上编出桌面程序，打成 ice3tier.app：桌面程序，加上随它附带的 i3t（安装服务时的种子，见 core-service.md 第 7.2 节）。
#
#   scripts/build-desktop-macos.sh [输出目录]      默认 target/desktop
#
# 签的是 ad-hoc 签名（codesign -s -），没有 Developer ID 签名和公证：从浏览器下载的要先
# `xattr -dr com.apple.quarantine ice3tier.app` 才打得开。
# 别的系统上没有要打的包：`cargo build --release -p i3t -p i3t-desktop`，把 i3t 和 i3t-desktop 放在同一个目录里，
# 再放上许可证（LICENSE-MIT、LICENSE-APACHE，图标里冰块的 desktop/assets/LICENSE-noto-emoji）。Windows 上还要发布包里的
# wintun.dll 和 wintun-LICENSE.txt：桌面程序安装服务之前会看 wintun.dll 在不在。
set -eu

cd "$(dirname "$0")/.."
out=${1:-target/desktop}
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)

# 编出来的程序在哪里问 cargo 自己：设了 CARGO_TARGET_DIR、CARGO_BUILD_TARGET（或者 cargo 配置里的 build.target-dir、
# build.target）时都不在 target/release。cargo 每编好（或者不用重编）一个目标说一行 JSON，程序的那一行里有 executable。
messages=$(cargo build --release -p i3t -p i3t-desktop --message-format=json-render-diagnostics)
# 一个程序一行；配置了几个 build.target 时同一个程序有几行，那样不知道该打哪一个，停下（旧的包还没删）。
built() {
    found=$(printf '%s\n' "$messages" | grep '"reason":"compiler-artifact"' | grep '"executable":"' | while IFS= read -r line; do
        if [ "$(printf '%s' "$line" | plutil -extract target.name raw -o - -)" = "$1" ]; then
            printf '%s\n' "$(printf '%s' "$line" | plutil -extract executable raw -o - -)"
        fi
    done)
    case $(printf '%s' "$found" | grep -c '') in
    0)
        echo "cargo 没有说 $1 编到了哪里" >&2
        exit 1
        ;;
    1) ;;
    *)
        printf '编出了不止一个 %s，一次只打一个目标的包（用 CARGO_BUILD_TARGET 选一个）：\n%s\n' "$1" "$found" >&2
        exit 1
        ;;
    esac
    printf '%s' "$found"
}
desktop=$(built i3t-desktop)
seed=$(built i3t)

app="$out/ice3tier.app"
rm -rf "${app:?}"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$desktop" "$app/Contents/MacOS/ice3tier"
# 种子和桌面程序在同一个目录里：桌面程序按这个位置找它。
cp "$seed" "$app/Contents/MacOS/i3t"
# 许可证跟着程序走：ice3tier 自己的，和图标里的冰块（Noto Emoji，Apache-2.0 要求随分发附上许可证）。
cp LICENSE-MIT LICENSE-APACHE desktop/assets/LICENSE-noto-emoji "$app/Contents/Resources/"

# 应用图标（Finder、启动台、登录项里的那个）：desktop/assets/app-icon.svg 用系统自带的 sips 画成 .icns 要的各种大小，
# iconutil 合起来。sips 按每种大小重新画矢量图，不是放大一张小图。
iconset="$out/ice3tier.iconset"
rm -rf "${iconset:?}"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" -s format png desktop/assets/app-icon.svg --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) -s format png desktop/assets/app-icon.svg --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/ice3tier.icns" "$iconset"
rm -rf "${iconset:?}"

# LSUIElement：菜单栏程序，启动时不在 Dock 里出现。
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>ice3tier</string>
  <key>CFBundleIconFile</key><string>ice3tier</string>
  <key>CFBundleIdentifier</key><string>com.github.fuqiuluo.ice3tier.desktop</string>
  <key>CFBundleName</key><string>ice3tier</string>
  <key>CFBundleDisplayName</key><string>ice3tier</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

codesign --force --deep -s - "$app"
echo "$app"
