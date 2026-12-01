#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
platform="$(go env GOOS)-$(go env GOARCH)"
name="agy-hub-provider-$platform"
package="dist/$name"
mkdir -p "$package/bin"
CGO_ENABLED=0 go build -trimpath -ldflags='-s -w' -o "$package/bin/codepet-provider-agy-hub" .
cp codepet-provider.json README.md THIRD_PARTY_LICENSES.txt "$package/"
if [ "$(uname -s)" = Darwin ] && [ "$(go env GOOS)" = darwin ]; then
  codesign --force --sign - "$package/bin/codepet-provider-agy-hub"
  codesign --verify --strict "$package/bin/codepet-provider-agy-hub"
fi
(cd dist && tar -czf "$name.tar.gz" "$name")
shasum -a 256 "dist/$name.tar.gz"
