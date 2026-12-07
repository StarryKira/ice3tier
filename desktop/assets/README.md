# desktop/assets

图标里的冰块是 🧊（U+1F9CA），取自 [googlefonts/noto-emoji](https://github.com/googlefonts/noto-emoji)
的 `2D/svg/emoji_u1f9ca.svg`（提交 9411589157168199e31fab898cb64ea633b6b81a）。那个目录下的图片是
Apache License 2.0，见 `LICENSE-noto-emoji`（原样复制自同一目录的 `LICENSE`）。下面两个文件都改过它，文件开头写着改了什么：

- `logo.svg`：ice3tier 的标志，和网站、WebUI 的一样是三块冰叠成"品"字：下面两块，上面一块压在它们中间。冰块的图形没有改，
  只是复制成三份、缩小、摆好位置。菜单栏图标（`src/icon.rs`）画的是它。
- `app-icon.svg`：应用图标，深蓝的圆角方块上放着 `logo.svg` 里的那三块冰，按 macOS 应用图标的格子（1024 的画布，四边各空 100）。
  `scripts/build-desktop-macos.sh` 打包时用 sips、iconutil 把它做成 `ice3tier.icns`。
