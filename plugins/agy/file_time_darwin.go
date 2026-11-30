package main

import (
	"os"
	"syscall"
)

// The native project config has no creation timestamp. On the supported macOS
// runtime use the config file's birth time instead of a zero sentinel.
func fileCreatedAt(info os.FileInfo) int64 {
	if stat, ok := info.Sys().(*syscall.Stat_t); ok {
		created := stat.Birthtimespec.Sec*1000 + stat.Birthtimespec.Nsec/1000000
		if created > 0 {
			return created
		}
	}
	return info.ModTime().UnixMilli()
}
