# Snap Mono 字体子集

`SnapMono.otf` 是 [Noto Sans Mono CJK SC Regular](https://github.com/notofonts/noto-cjk) 的改名子集。原字体和本子集均按 [SIL Open Font License 1.1](OFL.txt) 分发。字体版权归 Adobe 和 Google，子集不代表上游背书。

源文件来自 Ubuntu Noble 的 `fonts-noto-cjk` 包 `1:20230817+repack1-3`，包的 SHA-256 为 `7d64b985f6fe128c99eae5610d5c047338e572bdcfb2bb09736be01b824a7f6c`。使用 `usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc` 的第 7 号字面（从 0 开始计数）。裁剪保留 GB 2312 一级汉字、ASCII、常用标点和全角字符，共 4044 个码位，移除 hinting 和布局特性，改名为 Snap Mono。

在有 fontTools 4.46.0 的开发容器里，从仓库根目录运行以下命令可重建子集。运行时无需安装字体或 Python。

```sh
python3 -I crates/shenko-compact-snap/fonts/subset.py "$SOURCE_TTC" "$OUTPUT_OTF"
```

提交的字体为 825700 字节，SHA-256 为 `5fcfb1acc9e966aa6beb5a845241aaa9e9842a417a8efa05081e19be62f17c96`。
