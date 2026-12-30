package main

import (
	"context"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"runtime"
	"syscall"
	"time"

	"shiguang-server/internal/api"
	"shiguang-server/internal/config"
)

func main() {
	for _, arg := range os.Args[1:] {
		if arg == "--version" || arg == "-V" {
			fmt.Printf("shiguang-server %s\n", config.ServerVersion)
			return
		}
	}

	cfg, err := config.FromEnv()
	if err != nil {
		log.Fatalf("加载配置失败: %v", err)
	}
	if os.Getenv("GOMAXPROCS") == "" {
		runtime.GOMAXPROCS(cfg.Workers)
	}

	app, err := api.BuildApp(cfg, true)
	if err != nil {
		log.Fatalf("初始化拾光服务端失败: %v", err)
	}
	defer app.Close()

	httpSrv := &http.Server{
		Addr:              cfg.Bind,
		Handler:           app.Handler(),
		ReadHeaderTimeout: 30 * time.Second,
	}

	bootstrapPreview := cfg.BootstrapToken
	if len(bootstrapPreview) > 10 {
		bootstrapPreview = bootstrapPreview[:10]
	}

	errCh := make(chan error, 1)
	go func() {
		log.Printf(
			"拾光服务端已启动 http://%s (server_id=%s, workers=%d, bootstrap=%s...)",
			cfg.Bind, app.Store.ServerID(), cfg.Workers, bootstrapPreview,
		)
		if err := httpSrv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
			errCh <- err
		}
	}()

	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)

	select {
	case err := <-errCh:
		log.Fatalf("监听失败: %v", err)
	case <-sigCh:
		log.Println("收到退出信号，正在优雅关闭拾光服务端...")
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		_ = httpSrv.Shutdown(ctx)
	}
}
