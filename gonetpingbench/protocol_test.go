package main

import (
	"context"
	"flag"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/evanj/netpingbench/echopb"
	"google.golang.org/grpc"
)

// Run the real CLI in a subprocess so its global flags and os.Exit calls are tested.
func TestProtocolCLIProcess(t *testing.T) {
	if os.Getenv("NETPINGBENCH_PROTOCOL_TEST") != "1" {
		return
	}
	for i, arg := range os.Args {
		if arg == "--" {
			os.Args = append([]string{os.Args[0]}, os.Args[i+1:]...)
			break
		}
	}
	flag.CommandLine = flag.NewFlagSet(os.Args[0], flag.ExitOnError)
	main()
	os.Exit(0)
}

type countingListener struct {
	net.Listener
	accepts atomic.Int64
}

func (l *countingListener) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err == nil {
		l.accepts.Add(1)
	}
	return c, err
}

func TestClientProtocolSelection(t *testing.T) {
	for _, protocol := range []string{"default", "tcp", "grpc"} {
		t.Run(protocol, func(t *testing.T) {
			tcp, err := net.Listen("tcp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			countTCP := &countingListener{Listener: tcp}
			defer countTCP.Close()
			go func() {
				for {
					conn, err := countTCP.Accept()
					if err != nil {
						return
					}
					conn.SetDeadline(time.Now().Add(5 * time.Second))
					go handleTCPEchoConnection(conn)
				}
			}()
			grpcListener, err := net.Listen("tcp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			countGRPC := &countingListener{Listener: grpcListener}
			server := grpc.NewServer()
			echopb.RegisterEchoServer(server, newEchoServer())
			defer server.Stop()
			go func() { _ = server.Serve(countGRPC) }()
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			args := []string{"-test.run=^TestProtocolCLIProcess$", "--", "--remoteAddr=127.0.0.1", "--runDuration=20ms",
				"--tcpPort=" + strconv.Itoa(tcp.Addr().(*net.TCPAddr).Port), "--otherTCPPort=" + strconv.Itoa(tcp.Addr().(*net.TCPAddr).Port), "--grpcPort=" + strconv.Itoa(grpcListener.Addr().(*net.TCPAddr).Port)}
			if protocol != "default" {
				args = append(args, "--protocol="+protocol)
			}
			cmd := exec.CommandContext(ctx, os.Args[0], args...)
			cmd.Env = append(os.Environ(), "NETPINGBENCH_PROTOCOL_TEST=1")
			output, err := cmd.CombinedOutput()
			if err != nil {
				t.Fatalf("%v: %s", err, output)
			}
			wantTCP, wantGRPC := protocol != "grpc", protocol != "tcp"
			if (countTCP.accepts.Load() > 0) != wantTCP || (countGRPC.accepts.Load() > 0) != wantGRPC {
				t.Fatalf("protocol %s: TCP accepts=%d gRPC accepts=%d", protocol, countTCP.accepts.Load(), countGRPC.accepts.Load())
			}
			text := string(output)
			if strings.Contains(text, "label=tcp") != wantTCP || strings.Contains(text, "label=other_tcp") != wantTCP || strings.Contains(text, "label=grpc") != wantGRPC {
				t.Fatal(text)
			}
		})
	}
}

func TestClientProtocolErrorsExitNonzero(t *testing.T) {
	for _, tc := range []struct{ protocol, message string }{{"invalid", "must be all, tcp, or grpc"}, {"tcp", "TCP benchmark failed"}} {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestProtocolCLIProcess$", "--", "--remoteAddr=127.0.0.1", "--protocol="+tc.protocol, "--tcpPort=0")
		cmd.Env = append(os.Environ(), "NETPINGBENCH_PROTOCOL_TEST=1")
		output, err := cmd.CombinedOutput()
		cancel()
		if err == nil || !strings.Contains(string(output), tc.message) {
			t.Fatalf("protocol %s: err=%v output=%s", tc.protocol, err, output)
		}
	}
}
