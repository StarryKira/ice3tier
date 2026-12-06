#!/bin/sh
# 在 macOS 上编出桌面程序，打成 ice3tier.app：桌面程序，加上随它附带的 i3t（安装服务时的种子，见 core-service.md 第 7.2 节）。
#
#   scripts/build-desktop-macos.sh [输出目录]      默认 target/desktop
#
# 只做本机的架构，签的是 ad-hoc 签名（codesign -s -），没有 Developer ID 签名和公证：从浏览器下载的要先
# `xattr -dr com.apple.quarantine ice3tier.app` 才打得开。
# 别的系统上没有要打的包：`cargo build --release -p i3t -p i3t-desktop`，把 i3t 和 i3t-desktop 放在同一个目录里。
set -eu

cd "$(dirname "$0")/.."
out=${1:-target/desktop}
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)

cargo build --release -p i3t -p i3t-desktop
# 编出来的程序在 cargo 用的产物目录里：设了 CARGO_TARGET_DIR（或者 cargo 配置的 build.target-dir）时不是 target/。
built=$(cargo metadata --format-version 1 --no-deps | plutil -extract target_directory raw -o - -)/release

app="$out/ice3tier.app"
rm -rf "${app:?}"
mkdir -p "$app/Contents/MacOS"
cp "$built/i3t-desktop" "$app/Contents/MacOS/ice3tier"
# 种子和桌面程序在同一个目录里：桌面程序按这个位置找它。
cp "$built/i3t" "$app/Contents/MacOS/i3t"

# LSUIElement：菜单栏程序，启动时不在 Dock 里出现。
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>ice3tier</string>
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
