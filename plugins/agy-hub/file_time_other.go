//go:build !darwin

package main

import "os"

// Portable builds use the available config-file timestamp. Native execution on
// these platforms is not part of the current macOS delivery validation.
func fileCreatedAt(info os.FileInfo) int64 { return info.ModTime().UnixMilli() }
