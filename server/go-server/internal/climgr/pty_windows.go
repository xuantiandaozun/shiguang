//go:build windows

package climgr

import (
	"errors"
	"io"
	"os/exec"
	"sync"
)

type callbackWriter struct {
	fn func([]byte)
}

func (w callbackWriter) Write(p []byte) (int, error) {
	if len(p) > 0 {
		chunk := make([]byte, len(p))
		copy(chunk, p)
		w.fn(chunk)
	}
	return len(p), nil
}

type windowsPipeProcess struct {
	cmd      *exec.Cmd
	stdin    io.WriteCloser
	closeOne sync.Once
}

func (p *windowsPipeProcess) Write(data []byte) (int, error) {
	return p.stdin.Write(data)
}

func (p *windowsPipeProcess) closeStdin() {
	p.closeOne.Do(func() {
		_ = p.stdin.Close()
	})
}

func (p *windowsPipeProcess) Wait() (int, bool) {
	err := p.cmd.Wait()
	p.closeStdin()
	if err == nil {
		return 0, true
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode(), true
	}
	return 0, false
}

func (p *windowsPipeProcess) Kill() error {
	p.closeStdin()
	if p.cmd.Process != nil {
		return p.cmd.Process.Kill()
	}
	return nil
}

func startInteractiveProcess(cmdStr string, env []string, onOutput func([]byte)) (loginProcess, error) {
	cmd := exec.Command("powershell", "-NoProfile", "-Command", cmdStr)
	cmd.Env = env

	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	w := callbackWriter{fn: onOutput}
	cmd.Stdout = w
	cmd.Stderr = w

	if err := cmd.Start(); err != nil {
		_ = stdin.Close()
		return nil, err
	}

	return &windowsPipeProcess{
		cmd:   cmd,
		stdin: stdin,
	}, nil
}
