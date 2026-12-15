#!/bin/sh
set -eu
cd "$(dirname "$0")"
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
if [ "${1-}" = "--frame-generation" ]; then
    xcrun clang -O2 -fobjc-arc -fblocks -Wall -Wextra -Wconversion -Werror -fsanitize=undefined \
        -mmacosx-version-min=13.0 FrameGenerationTests.m ../FrameGeneration.m \
        -framework Foundation -framework CoreVideo -framework CoreMedia -framework VideoToolbox -o "$dir/frames"
    "$dir/frames"
    exit
fi
if [ "${1-}" = "--debug-bar" ] || [ "${1-}" = "--player-codecs" ]; then
    player_test=PlayerDebugTests
    if [ "$1" = "--player-codecs" ]; then player_test=PlayerCodecTests; fi
    xcrun clang -O1 -fobjc-arc -fblocks -Wall -Wextra -Wconversion -Werror -fsanitize=undefined \
        -mmacosx-version-min=13.0 "$player_test.m" ../Player.m ../FrameGeneration.m ../GameInput.m \
        -framework AppKit -framework CoreGraphics -framework QuartzCore -framework Metal -framework MetalFX \
        -framework CoreVideo -framework CoreMedia -framework VideoToolbox -o "$dir/player-test"
    "$dir/player-test"
    exit
fi
xcrun clang -O1 -fobjc-arc -fblocks -Wall -Wextra -Wconversion -Werror -fsanitize=undefined \
    -mmacosx-version-min=13.0 SystemAudioTests.m -framework AVFoundation -framework CoreMedia \
    -framework Foundation -framework ScreenCaptureKit -o "$dir/system-audio"
if [ "${1-}" = "--audio-only" ]; then
    "$dir/system-audio" "${2-}"
    exit
fi
"$dir/system-audio"
app="$dir/Nuvion Input Test.app"
mkdir -p "$app/Contents/MacOS"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.nuvion.test-input</string>
<key>CFBundleName</key><string>Nuvion Input Test</string>
<key>CFBundleExecutable</key><string>game-input</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
xcrun clang -O1 -fobjc-arc -fblocks -Wall -Wextra -Wconversion -Werror -fsanitize=undefined \
    -mmacosx-version-min=13.0 GameInputTests.m ../GameInput.m \
    -framework AppKit -framework CoreGraphics -framework QuartzCore -o "$app/Contents/MacOS/game-input"
if [ "${1-}" = "--mouse-only" ]; then
    "$app/Contents/MacOS/game-input" --mouse-only
    exit
fi
open -n -W --stdout "$dir/stdout" --stderr "$dir/stderr" "$app"
cat "$dir/stderr" "$dir/stdout"
grep -q '^AppKit game input passed' "$dir/stdout"
