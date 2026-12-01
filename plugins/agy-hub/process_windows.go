//go:build windows

package main

import (
	"os/exec"
	"strconv"
)

func prepareProcess(cmd *exec.Cmd) {}
func killProcess(cmd *exec.Cmd) {
	if cmd.Process != nil {
		_ = exec.Command("taskkill", "/PID", fmtPID(cmd), "/T", "/F").Run()
		_ = cmd.Process.Kill()
	}
}
func fmtPID(cmd *exec.Cmd) string { return strconv.Itoa(cmd.Process.Pid) }

func terminateProcess(cmd *exec.Cmd) { killProcess(cmd) }
