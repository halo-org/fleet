// Exercise both Fly clients against the same non-TTY wire subset, offline.
package interop

import (
	"bytes"
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/coder/websocket"
	legacy "github.com/superfly/sprites-go"
	current "github.com/superfly/sprites-go/v2"
)

func TestDirect(t *testing.T) {
	for _, generation := range []string{"legacy", "current"} {
		t.Run(generation, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			payload := bytes.Repeat([]byte{0, 1, 2, 3, 4, 255}, 32000)
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				t.Log(r.URL, "version:", r.Header.Get("Sprites-Api-Version"))
				if r.URL.Path != "/v1/sprites/fixture/exec" {
					http.NotFound(w, r) // no pooled control
					return
				}
				if r.Header.Get("Authorization") != "Bearer offline" || r.URL.Query().Get("cmd") != "cat" {
					t.Error("unexpected upgrade")
				}
				conn, err := websocket.Accept(w, r, nil)
				if err != nil {
					t.Error(err)
					return
				}
				defer conn.CloseNow()
				conn.SetReadLimit(1 << 20)
				err = conn.Write(ctx, websocket.MessageText, []byte(`{"type":"session_info","session_id":"123","tty":false}`))
				if err != nil {
					t.Error(err)
					return
				}
				for {
					kind, data, err := conn.Read(ctx)
					if err != nil || kind != websocket.MessageBinary || len(data) == 0 {
						t.Errorf("stdin %v %v", kind, err)
						return
					}
					if bytes.Equal(data, []byte{4}) {
						break
					}
					if data[0] != 0 {
						t.Error("bad input prefix")
						return
					}
					data[0] = 1
					if err := conn.Write(ctx, kind, data); err != nil {
						t.Error(err)
						return
					}
				}
				for _, msg := range [][]byte{{2, 3, 0, 255}, {3, 7}} {
					if err := conn.Write(ctx, websocket.MessageBinary, msg); err != nil {
						t.Error(err)
						return
					}
				}
				conn.Close(websocket.StatusNormalClosure, "exit 7")
			}))
			defer srv.Close()
			var out, diag bytes.Buffer
			var err error
			if generation == "legacy" {
				c := legacy.New("offline", legacy.WithBaseURL(srv.URL))
				defer c.Close()
				cmd := c.Sprite("fixture").CommandContext(ctx, "cat")
				cmd.Stdin, cmd.Stdout, cmd.Stderr = bytes.NewReader(payload), &out, &diag
				err = cmd.Run()
			} else {
				c := current.NewClient(current.WithToken("offline"), current.WithBaseURL(srv.URL+"/v1"))
				cmd := c.Sprites.Exec.Command("fixture", "cat")
				cmd.Stdin, cmd.Stdout, cmd.Stderr = bytes.NewReader(payload), &out, &diag
				err = cmd.RunStreaming(ctx)
			}
			var exit interface{ ExitCode() int }
			if !errors.As(err, &exit) || exit.ExitCode() != 7 || !bytes.Equal(out.Bytes(), payload) || !bytes.Equal(diag.Bytes(), []byte{3, 0, 255}) {
				t.Fatalf("out=%d stderr=%x err=%v", out.Len(), diag.Bytes(), err)
			}
		})
	}
}
