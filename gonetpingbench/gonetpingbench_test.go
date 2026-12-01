package main

import (
	"context"
	"crypto/tls"
	"net"
	"strconv"
	"sync"
	"testing"
	"time"
)

func TestTCPEchoClientMultipleRequests(t *testing.T) {
	for _, tc := range []struct {
		name                    string
		tlsEnabled              bool
		newConnectionPerRequest bool
	}{
		{name: "plaintext/persistent"},
		{name: "plaintext/new_connection_per_request", newConnectionPerRequest: true},
		{name: "tls/persistent", tlsEnabled: true},
		{name: "tls/new_connection_per_request", tlsEnabled: true, newConnectionPerRequest: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			listener, err := net.Listen("tcp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			// Register cleanup before certificate setup, which can fail.
			t.Cleanup(func() { listener.Close() })
			if tc.tlsEnabled {
				cert, err := newSelfSignedCertificate(nil)
				if err != nil {
					t.Fatal(err)
				}
				listener = tls.NewListener(listener, &tls.Config{Certificates: []tls.Certificate{cert}})
			}

			// Exercise the real TCP server handler with a bounded lifetime.
			// Client cleanup closes the final connection before waiting for handlers.
			var handlers sync.WaitGroup
			acceptDone := make(chan struct{})
			go func() {
				defer close(acceptDone)
				for {
					conn, err := listener.Accept()
					if err != nil {
						return
					}
					conn.SetDeadline(time.Now().Add(5 * time.Second))
					handlers.Go(func() {
						handleTCPEchoConnection(conn)
					})
				}
			}()
			t.Cleanup(func() {
				listener.Close()
				<-acceptDone
				handlers.Wait()
			})

			addr := listener.Addr().(*net.TCPAddr)
			client, err := newTCPEchoClient(addr.IP.String(), addr.Port, tc.tlsEnabled, tc.newConnectionPerRequest)
			if err != nil {
				t.Fatalf("create client: %v", err)
			}
			t.Cleanup(func() { client.conn.Close() })
			for request := 1; request <= 2; request++ {
				if err := client.conn.SetDeadline(time.Now().Add(5 * time.Second)); err != nil {
					t.Fatal(err)
				}
				if err := client.Echo(context.Background(), "ping "+strconv.Itoa(request)); err != nil {
					t.Fatalf("echo request %d failed: %v", request, err)
				}
			}
		})
	}
}
