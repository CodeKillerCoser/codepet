//go:build !darwin

package main

import "os"

func hubProxyEnvironment() []string { return os.Environ() }
