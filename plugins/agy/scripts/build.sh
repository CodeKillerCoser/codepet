#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
GO_BINARY="${GO_BINARY:-go}"
platform="$("$GO_BINARY" env GOOS)-$("$GO_BINARY" env GOARCH)"
package="dist/agy-provider-$platform"
mkdir -p "$package/bin"
CGO_ENABLED=0 "$GO_BINARY" build -trimpath -ldflags='-s -w' -o "$package/bin/codepet-provider-agy" .
cp codepet-provider.json "$package/codepet-provider.json"
cp README.md "$package/README.md"
cp VALIDATION.md "$package/VALIDATION.md"
cp PROVIDER-ACCEPTANCE.md "$package/PROVIDER-ACCEPTANCE.md"
cp THIRD_PARTY_LICENSES.txt "$package/THIRD_PARTY_LICENSES.txt"
if [ "$(uname -s)" = Darwin ] && [ "$("$GO_BINARY" env GOOS)" = darwin ]; then
  codesign --force --sign - "$package/bin/codepet-provider-agy"
fi
(cd dist && tar -czf "agy-provider-$platform.tar.gz" "agy-provider-$platform")
shasum -a 256 "$package/bin/codepet-provider-agy" "dist/agy-provider-$platform.tar.gz"
