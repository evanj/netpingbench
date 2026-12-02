package main

import (
	"bufio"
	"context"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/evanj/netpingbench/echopb"
	"google.golang.org/grpc"
)

func TestClientPayloadCLI(t *testing.T) {
	for _, tc := range []struct {
		name string
		flag string
		size int
	}{
		{name: "default", size: 64},
		{name: "empty", flag: "--payload-len=0", size: 0},
		{name: "large", flag: "--payload-len=65536", size: 65_536},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Both protocols and all workers must use the configured visible ASCII size.
			var mu sync.Mutex
			seen := map[string]int{}
			observe := func(protocol, message string) {
				mu.Lock()
				defer mu.Unlock()
				if len(message) != tc.size {
					t.Errorf("%s: got %d bytes, want %d", protocol, len(message), tc.size)
				}
				for _, b := range []byte(message) {
					if b < 0x21 || b > 0x7E {
						t.Errorf("%s: byte %#x outside visible ASCII", protocol, b)
						break
					}
				}
				seen[protocol]++
			}
			tcp, err := net.Listen("tcp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			var handlers sync.WaitGroup
			acceptDone := make(chan struct{})
			go func() {
				defer close(acceptDone)
				for {
					conn, err := tcp.Accept()
					if err != nil {
						return
					}
					handlers.Go(func() {
						defer conn.Close()
						conn.SetDeadline(time.Now().Add(5 * time.Second))
						reader := bufio.NewReader(conn)
						var payload string
						requests := 0
						for {
							line, err := reader.ReadString('\n')
							if err != nil {
								return
							}
							message := strings.TrimSuffix(line, "\n")
							if requests == 0 {
								payload = message
							} else if message != payload {
								t.Error("TCP worker changed its payload between requests")
							}
							requests++
							observe("tcp", message)
							if _, err := conn.Write([]byte(line)); err != nil {
								return
							}
						}
					})
				}
			}()
			t.Cleanup(func() {
				tcp.Close()
				<-acceptDone
				handlers.Wait()
			})
			grpcListener, err := net.Listen("tcp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			server := grpc.NewServer(grpc.UnaryInterceptor(func(ctx context.Context, req any, _ *grpc.UnaryServerInfo, handler grpc.UnaryHandler) (any, error) {
				observe("grpc", req.(*echopb.EchoRequest).GetInput())
				return handler(ctx, req)
			}))
			echopb.RegisterEchoServer(server, newEchoServer())
			t.Cleanup(server.Stop)
			go func() { _ = server.Serve(grpcListener) }()
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			args := []string{"-test.run=^TestProtocolCLIProcess$", "--", "--remoteAddr=127.0.0.1", "--runDuration=20ms",
				"--throughputThreads=2", "--tcpPort=" + strconv.Itoa(tcp.Addr().(*net.TCPAddr).Port),
				"--grpcPort=" + strconv.Itoa(grpcListener.Addr().(*net.TCPAddr).Port)}
			if tc.flag != "" {
				args = append(args, tc.flag)
			}
			cmd := exec.CommandContext(ctx, os.Args[0], args...)
			cmd.Env = append(os.Environ(), "NETPINGBENCH_PROTOCOL_TEST=1")
			output, err := cmd.CombinedOutput()
			if err != nil {
				t.Fatalf("%v: %s", err, output)
			}
			mu.Lock()
			defer mu.Unlock()
			for _, protocol := range []string{"tcp", "grpc"} {
				if seen[protocol] == 0 {
					t.Errorf("no %s requests", protocol)
				}
			}
			if strings.Count(string(output), "payload_len="+strconv.Itoa(tc.size)+" ") != 2 {
				t.Fatalf("payload size missing from results: %s", output)
			}
		})
	}
}

func TestClientPayloadCLIRejectsNegativeLength(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestProtocolCLIProcess$", "--", "--remoteAddr=127.0.0.1", "--payload-len=-1")
	cmd.Env = append(os.Environ(), "NETPINGBENCH_PROTOCOL_TEST=1")
	output, err := cmd.CombinedOutput()
	if err == nil || !strings.Contains(string(output), "--payload-len=-1; must be >= 0") {
		t.Fatalf("err=%v output=%s", err, output)
	}
}
