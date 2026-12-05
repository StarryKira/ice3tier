#!/bin/sh
# 在 macOS 上打出 ice3tier.app：桌面程序，加上随它附带的 i3t（安装服务时的种子，见 core-service.md 第 7.2 节）。
#
#   desktop/scripts/bundle-macos.sh [输出目录]      默认 desktop/target/bundle
#
# 只做本机的架构，签的是 ad-hoc 签名（codesign -s -），没有 Developer ID 签名和公证：从浏览器下载的要先
# `xattr -dr com.apple.quarantine ice3tier.app` 才打得开。
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
out=${1:-$root/desktop/target/bundle}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/desktop/Cargo.toml" | head -n 1)

cargo build --release --manifest-path "$root/Cargo.toml" -p i3t
cargo build --release --manifest-path "$root/desktop/Cargo.toml"

app="$out/ice3tier.app"
rm -rf "${app:?}"
mkdir -p "$app/Contents/MacOS"
cp "$root/desktop/target/release/i3t-desktop" "$app/Contents/MacOS/ice3tier"
# 种子和桌面程序在同一个目录里：桌面程序按这个位置找它。
cp "$root/target/release/i3t" "$app/Contents/MacOS/i3t"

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
