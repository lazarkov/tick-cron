//go:build !unix

package executor

import (
	"errors"
	"fmt"
	"os/exec"
)

func setProcessGroup(cmd *exec.Cmd) {}

func signalGroup(cmd *exec.Cmd, kill bool) {
	if cmd.Process != nil {
		_ = cmd.Process.Kill()
	}
}

func setUser(cmd *exec.Cmd, name string) error {
	if name != "" {
		return fmt.Errorf("run as %q: not supported on this platform", name)
	}
	return nil
}

func exitInfo(cmd *exec.Cmd, err error) (int, string) {
	if cmd.ProcessState == nil {
		return -1, fmt.Sprint(err)
	}
	if c := cmd.ProcessState.ExitCode(); c != 0 {
		return c, fmt.Sprintf("exit status %d", c)
	}
	return 0, ""
}

func acquireLock(path string) (func(), error) {
	return nil, errors.New("overlap locks are not supported on this platform")
}
