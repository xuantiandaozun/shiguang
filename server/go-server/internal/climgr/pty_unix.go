//go:build !windows

package climgr

import (
	"errors"
	"io"
	"os"
	"os/exec"
	"sync"
	"syscall"
	"time"

	"github.com/creack/pty"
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

type unixPTYProcess struct {
	cmd      *exec.Cmd
	ptmx     *os.File
	readDone chan struct{}
	closeOne sync.Once
}

func (p *unixPTYProcess) Write(data []byte) (int, error) {
	return p.ptmx.Write(data)
}

func (p *unixPTYProcess) closePTY() {
	p.closeOne.Do(func() {
		_ = p.ptmx.Close()
	})
}

func (p *unixPTYProcess) Wait() (int, bool) {
	err := p.cmd.Wait()
	select {
	case <-p.readDone:
	case <-time.After(300 * time.Millisecond):
	}
	p.closePTY()
	<-p.readDone

	if err == nil {
		return 0, true
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode(), true
	}
	return 0, false
}

func (p *unixPTYProcess) Kill() error {
	if p.cmd.Process != nil {
		_ = syscall.Kill(-p.cmd.Process.Pid, syscall.SIGKILL)
		_ = p.cmd.Process.Kill()
	}
	p.closePTY()
	return nil
}

type unixPipeProcess struct {
	cmd      *exec.Cmd
	stdin    io.WriteCloser
	closeOne sync.Once
}

func (p *unixPipeProcess) Write(data []byte) (int, error) {
	return p.stdin.Write(data)
}

func (p *unixPipeProcess) closeStdin() {
	p.closeOne.Do(func() {
		_ = p.stdin.Close()
	})
}

func (p *unixPipeProcess) Wait() (int, bool) {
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

func (p *unixPipeProcess) Kill() error {
	p.closeStdin()
	if p.cmd.Process != nil {
		return p.cmd.Process.Kill()
	}
	return nil
}

func startInteractiveProcess(cmdStr string, env []string, onOutput func([]byte)) (loginProcess, error) {
	cmd := exec.Command("bash", "-lc", cmdStr)
	cmd.Env = env

	ptmx, err := pty.StartWithSize(cmd, &pty.Winsize{Rows: 36, Cols: 120})
	if err == nil {
		readDone := make(chan struct{})
		go func() {
			defer close(readDone)
			buf := make([]byte, 2048)
			for {
				n, rerr := ptmx.Read(buf)
				if n > 0 {
					chunk := make([]byte, n)
					copy(chunk, buf[:n])
					onOutput(chunk)
				}
				if rerr != nil {
					return
				}
			}
		}()
		return &unixPTYProcess{
			cmd:      cmd,
			ptmx:     ptmx,
			readDone: readDone,
		}, nil
	}

	// Fallback to pipes if PTY allocation is unavailable in a restricted environment.
	fallback := exec.Command("bash", "-lc", cmdStr)
	fallback.Env = env
	stdin, err := fallback.StdinPipe()
	if err != nil {
		return nil, err
	}
	w := callbackWriter{fn: onOutput}
	fallback.Stdout = w
	fallback.Stderr = w

	if err := fallback.Start(); err != nil {
		_ = stdin.Close()
		return nil, err
	}

	return &unixPipeProcess{
		cmd:   fallback,
		stdin: stdin,
	}, nil
}
