#!/bin/sh
# 打包成 macOS 应用：target/release/db_boy.app 和 target/release/db_boy.dmg
# 未做 Apple 公证（需要开发者账号）；本机使用已做 ad-hoc 签名。首次在别的机器上打开：右键 → 打开。
# 用法：scripts/bundle.sh
set -e
cd "$(dirname "$0")/.."
cargo build --release -p db_boy -p dbboy
APP="target/release/db_boy.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
cp target/release/db_boy "$APP/Contents/MacOS/db_boy"
cp target/release/dbboy "$APP/Contents/Resources/bin/dbboy"   # 命令行与 MCP 服务一并带上
TMP=$(mktemp -d)
python3 scripts/make_icon.py "$TMP/AppIcon.iconset"
iconutil -c icns "$TMP/AppIcon.iconset" -o "$APP/Contents/Resources/AppIcon.icns"
rm -rf "$TMP"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>db_boy</string>
  <key>CFBundleDisplayName</key><string>db_boy</string>
  <key>CFBundleIdentifier</key><string>com.usight.db-boy</string>
  <key>CFBundleExecutable</key><string>db_boy</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
</dict>
</plist>
PLIST
codesign --force --deep -s - "$APP" 2>/dev/null || echo "（ad-hoc 签名失败，已跳过）"
DMG="target/release/db_boy.dmg"
STAGE=$(mktemp -d)
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "db_boy" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"
echo "已打包：$APP"
echo "安装包：$DMG ($(du -h "$DMG" | cut -f1))"
