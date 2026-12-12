// Command tlsrelay gives an engine's Unix socket a TLS listener on
// loopback, as dockerd's own `--tlsverify` listener serves one: Go's
// crypto/tls with go-connections' ServerDefault (TLS 1.2 and later, its
// cipher suites), a server certificate, and, with -clientca, client
// certificates that CA signed required. Each connection's plaintext is
// copied both ways to a new connection to the target until both sides
// have closed; a close_notify or a closed target closes only the sending
// half, as a hijacked engine stream needs. Nothing is parsed or rewritten.
// A handshake whose first record reads as an HTTP request is answered as
// net/http's server answers it on dockerd's TLS port.
//
//	tlsrelay -cert server.crt -key server.key [-clientca ca.crt] [-maxtls12] -target unix:PATH|tcp:HOST:PORT
//
// It listens on 127.0.0.1 at a free port and prints the address, then
// serves until it is killed.
package main

import (
	"crypto/ecdsa"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
)

func main() {
	certFile := flag.String("cert", "", "server certificate (PEM)")
	keyFile := flag.String("key", "", "server key (PEM)")
	clientCA := flag.String("clientca", "", "require client certificates this CA signed")
	maxTLS12 := flag.Bool("maxtls12", false, "offer TLS 1.2 at most")
	target := flag.String("target", "", "unix:PATH or tcp:HOST:PORT")
	encryptedKey := flag.String("write-encrypted-key", "", "write -key in legacy encrypted PEM for the client rejection case")
	flag.Parse()
	if *encryptedKey != "" {
		writeEncryptedKey(*keyFile, *encryptedKey)
		return
	}
	network, address, ok := strings.Cut(*target, ":")
	if !ok || (network != "unix" && network != "tcp") {
		fail("bad -target %q; use unix:PATH or tcp:HOST:PORT", *target)
	}
	pair, err := tls.LoadX509KeyPair(*certFile, *keyFile)
	if err != nil {
		fail("%v", err)
	}
	config := &tls.Config{
		MinVersion:   tls.VersionTLS12,
		Certificates: []tls.Certificate{pair},
		CipherSuites: []uint16{
			tls.TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
			tls.TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
			tls.TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
			tls.TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
			tls.TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
			tls.TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
		},
	}
	if *maxTLS12 {
		config.MaxVersion = tls.VersionTLS12
	}
	if *clientCA != "" {
		pem, err := os.ReadFile(*clientCA)
		if err != nil {
			fail("%v", err)
		}
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(pem) {
			fail("%s holds no certificate", *clientCA)
		}
		config.ClientCAs = pool
		config.ClientAuth = tls.RequireAndVerifyClientCert
	}
	listener, err := tls.Listen("tcp", "127.0.0.1:0", config)
	if err != nil {
		fail("%v", err)
	}
	fmt.Println(listener.Addr().String())
	for {
		conn, err := listener.Accept()
		if err != nil {
			fail("%v", err)
		}
		go serve(conn.(*tls.Conn), network, address)
	}
}

func writeEncryptedKey(input, output string) {
	data, err := os.ReadFile(input)
	if err != nil {
		fail("%v", err)
	}
	block, _ := pem.Decode(data)
	if block == nil {
		fail("no PEM key in %s", input)
	}
	key, err := x509.ParsePKCS8PrivateKey(block.Bytes)
	if err != nil {
		fail("%v", err)
	}
	ec, ok := key.(*ecdsa.PrivateKey)
	if !ok {
		fail("expected an ECDSA fixture key")
	}
	der, err := x509.MarshalECPrivateKey(ec)
	if err != nil {
		fail("%v", err)
	}
	encrypted, err := x509.EncryptPEMBlock(rand.Reader, "EC PRIVATE KEY", der, []byte("c13"), x509.PEMCipherAES128)
	if err != nil {
		fail("%v", err)
	}
	if err := os.WriteFile(output, pem.EncodeToMemory(encrypted), 0600); err != nil {
		fail("%v", err)
	}
}

func serve(client *tls.Conn, network, address string) {
	defer client.Close()
	if err := client.Handshake(); err != nil {
		if record, ok := err.(tls.RecordHeaderError); ok && record.Conn != nil && looksLikeHTTP(record.RecordHeader) {
			_, _ = io.WriteString(record.Conn, "HTTP/1.0 400 Bad Request\r\n\r\nClient sent an HTTP request to an HTTPS server.\n")
			_ = record.Conn.Close()
		}
		return
	}
	upstream, err := net.Dial(network, address)
	if err != nil {
		fmt.Fprintf(os.Stderr, "tlsrelay: %v\n", err)
		return
	}
	defer upstream.Close()
	sent := make(chan struct{})
	go func() {
		_, _ = io.Copy(upstream, client)
		if half, ok := upstream.(interface{ CloseWrite() error }); ok {
			_ = half.CloseWrite()
		}
		close(sent)
	}()
	_, _ = io.Copy(client, upstream)
	_ = client.CloseWrite()
	<-sent
}

func looksLikeHTTP(header [5]byte) bool {
	switch string(header[:]) {
	case "GET /", "HEAD ", "POST ", "PUT /", "OPTIO":
		return true
	}
	return false
}

func fail(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "tlsrelay: "+format+"\n", args...)
	os.Exit(1)
}
