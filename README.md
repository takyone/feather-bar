<p align="center">
  <img src="assets/FeatherBar.png" width="128" height="128" alt="FeatherBar icon" />
</p>

# FeatherBar

羽のように軽い Rust 製 macOS 27 メニューバー整理ツールです。  
画面収録や常時ポーリングを使わず、**アイドル時 CPU `0.0%`** でメニューバーのアイコンをすっきり整理します。

## 特徴

- **アイドル時 CPU ほぼ `0.0%` / 画面収録権限不要**
- **macOS 27 Native Hiding 対応**：古い `NSStatusItem.length = 10000` スペーサーハックを使わず、macOS 標準の `System Settings > Menu Bar` と同じ仕組みでアプリをネイティブに非表示にします。
- **シングルアイコン＆フローティングバー専用**：
  - メニューバー上にはトグルアイコン 1 個のみ（閉じ＝枠線 / 開き＝塗りつぶし）。
  - クリックすると直下に **1 行のすりガラスフローティングバー** が開きます。
- **直感的な操作（一括＆ドラッグ両対応）**：
  - **一括追加**：右クリック（または `⚙`）→ `Hide All Menu Bar Apps` で一発全隠し、または `Select Apps to Hide…` で複数アプリをチェックして `Apply` でまとめて反映。
  - **個別ドラッグ**：上のメニューバーから `⌘ + ドラッグ`（または `⌥ + ドラッグ`）でバーへ引きずり下ろして格納、バーから上へドラッグして再表示。
  - **バー内アイコンをクリック**：一時的にネイティブ表示してメニューを開き、使い終わったら自動で再び隠します。

## 動作要件

- macOS 27 以降（Apple Silicon / Intel）
- Rust toolchain (`cargo`) & Xcode Command Line Tools

## ビルド & インストール

```bash
make test
make install
open /Applications/FeatherBar.app
```

## 初回セットアップ

1. メニューバーの `FeatherBar` アイコンをクリックし、**`1. Grant Menu Bar App List Access`** から `group.com.apple.controlcenter.plist` を選択して許可します。
2. **`2. Grant Accessibility`** からシステム設定のアクセシビリティで `FeatherBar` を許可して再起動します。

## 免責事項 / 安全設計

- 本ツールは macOS の Control Center 内部設定ファイル（`~/Library/Group Containers/group.com.apple.controlcenter/Library/Preferences/group.com.apple.controlcenter.plist`）をユーザー明示許可のうえで操作する実験的なオープンソースツールです。将来の macOS アップデートにより仕様変更され動作しなくなる可能性があります。
- 初回書き込み前に `~/Library/Application Support/FeatherBar/group.com.apple.controlcenter.backup.plist` へ自動バックアップを保存します。また、`⚙` → **`Show All Hidden Apps`** でいつでも一括復元できます。

## 関連プロジェクト

- [feather-mixer](https://github.com/takyone/feather-mixer) — 仮想ドライバ不要の Rust 製アプリ別音量ミキサー

## License

MIT
