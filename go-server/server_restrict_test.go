package main

import (
	"bytes"
	"encoding/json"
	"io"
	"mime/multipart"
	"net/http"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	natsserver "github.com/nats-io/nats-server/v2/server"
	"golang.org/x/crypto/bcrypt"

	"nats-explorer/internal/auth"
	"nats-explorer/internal/settings"
)

// An account narrowed to some connections sees those and no others: in the
// connection list, behind a connId, in a path, on the socket, and it may
// neither open a connection by another name nor act on all of them.
func TestServerRestrictedAccount(t *testing.T) {
	ns := startNATS(t)
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\n" +
			"lab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	if len(users[1].Connections) != 1 || users[1].Connections[0] != "lab*" {
		t.Fatalf("users = %+v", users)
	}
	srv := newTestServer(t, serverConfig{users: users})
	ops := &apiClient{t: t, base: srv.URL, basic: "ops:pw"}
	lab := &apiClient{t: t, base: srv.URL, basic: "lab:pw"}
	for _, c := range []map[string]interface{}{
		{"id": "p1", "name": "prod", "servers": []string{ns.ClientURL()}, "authMethod": "none"},
		{"id": "l1", "name": "lab-east", "servers": []string{ns.ClientURL()}, "authMethod": "none"},
	} {
		if st := ops.do("POST", "/api/connect", c, nil); st != 200 {
			t.Fatalf("connect %v: %d", c["name"], st)
		}
	}
	defer ops.do("POST", "/api/disconnect-all", nil, nil)

	var list []map[string]interface{}
	lab.do("GET", "/api/connections", nil, &list)
	if len(list) != 1 || list[0]["name"] != "lab-east" {
		t.Fatalf("lab sees %v", list)
	}
	ops.do("GET", "/api/connections", nil, &list)
	if len(list) != 2 {
		t.Fatalf("ops sees %v", list)
	}
	if st := lab.do("GET", "/api/streams?connId=p1", nil, nil); st != 403 {
		t.Fatalf("lab read prod's streams: %d", st)
	}
	if st := lab.do("GET", "/api/streams?connId=l1", nil, nil); st != 200 {
		t.Fatalf("lab could not read its own streams: %d", st)
	}
	if st := lab.do("GET", "/api/server/p1", nil, nil); st != 403 {
		t.Fatalf("lab read prod's server info by path: %d", st)
	}
	if st := lab.do("POST", "/api/connect", map[string]interface{}{"id": "x", "name": "prod-2", "servers": []string{ns.ClientURL()}, "authMethod": "none"}, nil); st != 403 {
		t.Fatalf("lab opened a connection by another name: %d", st)
	}
	if st := lab.do("POST", "/api/connect", map[string]interface{}{"id": "p1", "name": "lab-2", "servers": []string{ns.ClientURL()}, "authMethod": "none"}, nil); st != 403 {
		t.Fatalf("lab took the place of prod: %d", st)
	}
	if st := lab.do("POST", "/api/disconnect", map[string]string{"connId": "p1"}, nil); st != 403 {
		t.Fatalf("lab disconnected prod: %d", st)
	}
	for _, path := range []string{"/api/publish", "/api/request", "/api/run"} {
		body := map[string]interface{}{"connId": "p1", "subject": "a", "payload": "x", "mode": "publish", "count": 1, "timeout": 100}
		if st := lab.do("POST", path, body, nil); st != 403 {
			t.Fatalf("lab sent on prod with %s: %d", path, st)
		}
		// Naming its own connection in the query does not help.
		if st := lab.do("POST", path+"?connId=l1", body, nil); st != 403 {
			t.Fatalf("lab sent on prod with %s and its own connection in the query: %d", path, st)
		}
	}
	if st := lab.do("POST", "/api/publish", map[string]string{"connId": "l1", "subject": "a", "payload": "x"}, nil); st != 200 {
		t.Fatalf("lab could not publish on its own connection: %d", st)
	}
	if st := lab.do("POST", "/api/disconnect-all", nil, nil); st != 403 {
		t.Fatalf("lab disconnected everything: %d", st)
	}
	if st := lab.do("DELETE", "/api/history", nil, nil); st != 403 {
		t.Fatalf("lab cleared every history: %d", st)
	}
	if st := lab.do("PUT", "/api/history/persistence", map[string]interface{}{"enabled": false}, nil); st != 403 {
		t.Fatalf("lab changed the persistence of every connection: %d", st)
	}

	// The socket says the same: only lab's connection, only lab's stats.
	hdr := http.Header{}
	req, _ := http.NewRequest("GET", srv.URL, nil)
	req.SetBasicAuth("lab", "pw")
	hdr.Set("Authorization", req.Header.Get("Authorization"))
	ws, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http")+"/ws", hdr)
	if err != nil {
		t.Fatal(err)
	}
	defer ws.Close()
	ev := readEvent(t, ws, "connections")
	data, _ := ev["data"].([]interface{})
	if len(data) != 1 || data[0].(map[string]interface{})["id"] != "l1" {
		t.Fatalf("lab's socket lists %v", data)
	}
	for i := 0; i < 6; i++ {
		ev := readEvent(t, ws, "stats")
		if ev["connId"] != "l1" {
			t.Fatalf("lab's socket got stats of %v", ev["connId"])
		}
	}
}

// A bundle is a connection too: an account that may not use it finds none.
// And no answer carries the password of a server URL.
func TestServerRestrictedBundleAndURLPasswords(t *testing.T) {
	ns, err := natsserver.NewServer(&natsserver.Options{Host: "127.0.0.1", Port: -1, NoLog: true, NoSigs: true, Username: "u", Password: "s3cr3t-pw"})
	if err != nil {
		t.Fatal(err)
	}
	go ns.Start()
	t.Cleanup(ns.Shutdown)
	if !ns.ReadyForConnections(5 * time.Second) {
		t.Fatal("nats-server did not start")
	}
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\nlab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	srv := newTestServer(t, serverConfig{users: users})
	call := func(who, method, path, contentType, body string) (int, string) {
		t.Helper()
		req, _ := http.NewRequest(method, srv.URL+path, strings.NewReader(body))
		req.SetBasicAuth(who, "pw")
		req.Header.Set("Content-Type", contentType)
		res, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer res.Body.Close()
		b, _ := io.ReadAll(res.Body)
		if strings.Contains(string(b), "s3cr3t-pw") {
			t.Errorf("%s %s shows the password: %s", method, path, b)
		}
		return res.StatusCode, string(b)
	}
	const js = "application/json"
	url := "nats://u:s3cr3t-pw@" + ns.Addr().String()
	if st, b := call("ops", "POST", "/api/connect", js, `{"id":"p1","servers":["`+url+`"]}`); st != 200 {
		t.Fatalf("connect: %d %s", st, b)
	}
	defer call("ops", "POST", "/api/disconnect-all", js, "")
	for _, path := range []string{"/api/connections", "/api/server/p1", "/api/connections/p1/log"} {
		if st, b := call("ops", "GET", path, js, ""); st != 200 {
			t.Fatalf("%s: %d %s", path, st, b)
		}
	}

	st, zipped := call("ops", "GET", "/api/bundle?connId=p1", js, "")
	if st != 200 {
		t.Fatalf("export: %d %s", st, zipped)
	}
	var form bytes.Buffer
	mw := multipart.NewWriter(&form)
	part, _ := mw.CreateFormFile("file", "b.zip")
	io.WriteString(part, zipped)
	mw.Close()
	st, b := call("ops", "POST", "/api/bundle/import", mw.FormDataContentType(), form.String())
	var made struct{ ID string }
	json.Unmarshal([]byte(b), &made)
	if st != 200 || made.ID == "" {
		t.Fatalf("import: %d %s", st, b)
	}
	for _, step := range []struct {
		who, method string
		want        int
	}{{"lab", "GET", 404}, {"lab", "DELETE", 404}, {"ops", "GET", 200}, {"ops", "DELETE", 204}} {
		if st, _ := call(step.who, step.method, "/api/bundle/"+made.ID, js, ""); st != step.want {
			t.Fatalf("%s %s: %d, want %d", step.who, step.method, st, step.want)
		}
	}
}

// The saved connections: a viewer gets them without credentials, an account
// narrowed to some connections gets and saves only those.
func TestServerSavedConnectionsPerAccount(t *testing.T) {
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\neve:viewer:" + mustBcrypt(t, "pw") + "\nlab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	store, err := settings.Open(dir, settings.NewSecretStore(dir, false))
	if err != nil {
		t.Fatal(err)
	}
	srv := newTestServer(t, serverConfig{users: users, settings: store})
	as := func(who string) *apiClient { return &apiClient{t: t, base: srv.URL, basic: who + ":pw"} }
	read := func(who string) string {
		t.Helper()
		var got struct {
			Entries map[string]json.RawMessage `json:"entries"`
		}
		if st := as(who).do("GET", "/api/settings", nil, &got); st != 200 {
			t.Fatalf("%s: %d", who, st)
		}
		return string(got.Entries["ne.connections.v2"])
	}
	const key = "/api/settings/ne.connections.v2"
	type list []map[string]any
	prod := map[string]any{"id": "p1", "name": "prod u:url-pw@prod:4222", "pass": "prod-pw", "servers": []string{"nats://u:url-pw@prod:4222,b:url2-pw@prod", "tok-pw@prod2"}}
	if st := as("ops").do("PUT", key, list{prod, {"id": "l1", "name": "lab-1", "pass": "lab-pw"}}, nil); st != 200 {
		t.Fatalf("save: %d", st)
	}
	if got := read("eve"); strings.Contains(got, "-pw") || !strings.Contains(got, "prod") {
		t.Fatalf("a viewer reads %s", got)
	}
	if got := read("lab"); strings.Contains(got, "prod") || !strings.Contains(got, "lab-pw") {
		t.Fatalf("lab reads %s", got)
	}
	for _, bad := range []list{
		{prod},
		{{"id": "p1", "name": "lab-2"}},
		{{"id": "p1", "ID": "l1", "name": "lab-2"}},
		{{"ID": "p1", "name": "lab-2"}},
		{{"id": "l2", "ID": "p1", "name": "lab-2"}},
		{{"name": "lab-2"}},
	} {
		if st := as("lab").do("PUT", key, bad, nil); st != 403 {
			t.Fatalf("lab saved %v: %d", bad, st)
		}
	}
	if st := as("lab").do("PUT", key, list{{"id": "l2", "name": "lab-2", "pass": "new-pw"}}, nil); st != 200 {
		t.Fatalf("lab could not save its own: %d", st)
	}
	if got := read("ops"); !strings.Contains(got, "prod-pw") || !strings.Contains(got, "new-pw") || strings.Contains(got, "lab-1") {
		t.Fatalf("after lab saved, ops reads %s", got)
	}
	for _, entry := range []string{"ne.historyDb.v1", "ne.alerts.v1", "ne.alerts.maintenance.v1", "ne.schemas.v1", "ne.connections.v2"} {
		if st := as("lab").do("DELETE", "/api/settings/"+entry, nil, nil); st != 403 {
			t.Fatalf("lab deleted %s: %d", entry, st)
		}
	}
	if st := as("lab").do("PUT", "/api/settings/ne.historyDb.v1", map[string]bool{"enabled": false}, nil); st != 403 {
		t.Fatalf("lab changed what the history records: %d", st)
	}
	if st := as("lab").do("PUT", "/api/settings/ne.bookmarks.v1", []string{}, nil); st != 200 {
		t.Fatalf("lab could not save a bookmark: %d", st)
	}
}

// A closed connection still belongs to the name it was open under, also after
// a restart: opening its id again under another name would hand over what was
// recorded of it.
func TestServerRestrictedClosedConnection(t *testing.T) {
	ns := startNATS(t)
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\nlab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	start := func() (ops, lab *apiClient, stop func()) {
		store, err := settings.Open(dir, settings.NewSecretStore(dir, false))
		if err != nil {
			t.Fatal(err)
		}
		srv := newTestServer(t, serverConfig{users: users, settings: store, historyDB: filepath.Join(dir, "history.db"), historyManaged: true})
		return &apiClient{t: t, base: srv.URL, basic: "ops:pw"}, &apiClient{t: t, base: srv.URL, basic: "lab:pw"}, srv.Close
	}
	open := func(who *apiClient, id, name string) int {
		return who.do("POST", "/api/connect", map[string]any{"id": id, "name": name, "servers": []string{ns.ClientURL()}, "authMethod": "none"}, nil)
	}
	closeConn := func(who *apiClient, id string) {
		t.Helper()
		if st := who.do("POST", "/api/disconnect", map[string]string{"connId": id}, nil); st != 200 {
			t.Fatalf("disconnect %s: %d", id, st)
		}
	}
	refused := func(when string, lab *apiClient) {
		t.Helper()
		if st := open(lab, "p1", "lab-2"); st != 403 {
			t.Fatalf("%s, lab opened prod's id: %d", when, st)
		}
		if st := lab.do("PUT", "/api/settings/ne.connections.v2", []map[string]any{{"id": "p1", "name": "lab-2"}}, nil); st != 403 {
			t.Fatalf("%s, lab saved prod's id: %d", when, st)
		}
		if st := lab.do("GET", "/api/history?subject=a&connId=p1", nil, nil); st != 403 {
			t.Fatalf("%s, lab read prod's history: %d", when, st)
		}
	}

	ops, lab, stop := start()
	if st := open(ops, "p1", "prod"); st != 200 {
		t.Fatalf("connect: %d", st)
	}
	closeConn(ops, "p1")
	refused("closed", lab)
	// Its own it opens again, under another name of its own too.
	for _, name := range []string{"lab-1", "lab-1", "lab-one"} {
		if st := open(lab, "l1", name); st != 200 {
			t.Fatalf("lab opens its own as %s: %d", name, st)
		}
		closeConn(lab, "l1")
	}
	stop()

	ops, lab, stop = start()
	defer stop()
	refused("after a restart", lab)
	if st := open(lab, "l1", "lab-1"); st != 200 {
		t.Fatalf("after a restart, lab opens its own: %d", st)
	}
	closeConn(lab, "l1")
	// Saved by somebody else and never open: not free either.
	if st := ops.do("PUT", "/api/settings/ne.connections.v2", []map[string]any{{"id": "p2", "name": "prod-2"}}, nil); st != 200 {
		t.Fatalf("save: %d", st)
	}
	if st := open(lab, "p2", "lab-2"); st != 403 {
		t.Fatalf("lab opened the id of a saved connection: %d", st)
	}
	// Whoever runs the server may hand it over.
	if st := open(ops, "p1", "lab-3"); st != 200 {
		t.Fatalf("ops renames: %d", st)
	}
	if st := lab.do("GET", "/api/history?subject=a&connId=p1", nil, nil); st != 200 {
		t.Fatalf("lab reads what became its own: %d", st)
	}
	closeConn(ops, "p1")
}

// Switching the history off leaves its file, and with it the names: an id
// that is taken meanwhile would give its history away once it is on again.
func TestServerRestrictedWhileHistoryIsOff(t *testing.T) {
	ns := startNATS(t)
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\nlab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	start := func() (ops, lab *apiClient, stop func()) {
		store, err := settings.Open(dir, settings.NewSecretStore(dir, false))
		if err != nil {
			t.Fatal(err)
		}
		srv := newTestServer(t, serverConfig{users: users, settings: store, historyDB: filepath.Join(dir, "history.db")})
		return &apiClient{t: t, base: srv.URL, basic: "ops:pw"}, &apiClient{t: t, base: srv.URL, basic: "lab:pw"}, srv.Close
	}
	record := func(who *apiClient, on bool) {
		t.Helper()
		if st := who.do("PUT", "/api/history/persistence", map[string]any{"enabled": on, "retention": "24h", "fullText": true}, nil); st != 200 {
			t.Fatalf("history on=%v: %d", on, st)
		}
	}
	open := func(who *apiClient, id, name string) int {
		return who.do("POST", "/api/connect", map[string]any{"id": id, "name": name, "servers": []string{ns.ClientURL()}, "authMethod": "none"}, nil)
	}
	ops, _, stop := start()
	record(ops, true)
	if st := open(ops, "p1", "prod"); st != 200 {
		t.Fatalf("connect: %d", st)
	}
	ops.do("POST", "/api/disconnect-all", nil, nil)
	record(ops, false)
	stop()

	ops, lab, stop := start()
	defer stop()
	defer ops.do("POST", "/api/disconnect-all", nil, nil)
	if st := open(lab, "p1", "lab-2"); st != 403 {
		t.Fatalf("lab opened prod's id while the history was off: %d", st)
	}
	if st := open(lab, "l1", "lab-1"); st != 200 {
		t.Fatalf("lab opens its own: %d", st)
	}
}

// The alert rules hold for every connection: only an admin of all of them
// changes them or sees where they send to.
func TestServerAlertRulesPerAccount(t *testing.T) {
	ns := startNATS(t)
	users, err := auth.ParseUsers(strings.NewReader(
		"ops:admin:" + mustBcrypt(t, "pw") + "\neve:viewer:" + mustBcrypt(t, "pw") + "\nlab:admin:" + mustBcrypt(t, "pw") + ":lab*\n"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	store, err := settings.Open(dir, settings.NewSecretStore(dir, false))
	if err != nil {
		t.Fatal(err)
	}
	srv := newTestServer(t, serverConfig{users: users, settings: store})
	as := func(who string) *apiClient { return &apiClient{t: t, base: srv.URL, basic: who + ":pw"} }
	hook := "http://127.0.0.1:1/s3cr3t-hook"
	rule := map[string]any{"id": "r1", "name": "Hot", "pattern": "al.>", "expr": "payload.t > 30", "severity": "critical", "enabled": true, "webhook": hook, "email": "s3cr3t@example.com"}
	if st := as("ops").do("PUT", "/api/alerts/rules/r1", rule, nil); st != 200 {
		t.Fatalf("ops saves a rule: %d", st)
	}
	for _, who := range []string{"eve", "lab"} {
		for _, c := range []struct {
			method, path string
			body         any
		}{
			{"PUT", "/api/alerts/rules", []any{}},
			{"PUT", "/api/alerts/rules/r2", rule},
			{"PUT", "/api/alerts/rules/x%2Ftest", rule},
			{"DELETE", "/api/alerts/rules/r1", nil},
			{"PUT", "/api/alerts/maintenance", []any{}},
		} {
			if st := as(who).do(c.method, c.path, c.body, nil); st != 403 {
				t.Errorf("%s: %s %s: %d", who, c.method, c.path, st)
			}
		}
	}
	if st := as("lab").do("POST", "/api/alerts/rules/r2/test", rule, nil); st != 200 {
		t.Errorf("lab tries a rule: %d", st)
	}

	// A webhook that fails, seen over the socket and in the log.
	hdr := http.Header{}
	req, _ := http.NewRequest("GET", srv.URL, nil)
	req.SetBasicAuth("eve", "pw")
	hdr.Set("Authorization", req.Header.Get("Authorization"))
	sock, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http")+"/ws", hdr)
	if err != nil {
		t.Fatal(err)
	}
	defer sock.Close()
	if st := as("ops").do("POST", "/api/connect", map[string]any{"id": "l1", "name": "lab-1", "servers": []string{ns.ClientURL()}, "authMethod": "none"}, nil); st != 200 {
		t.Fatalf("connect: %d", st)
	}
	defer as("ops").do("POST", "/api/disconnect-all", nil, nil)
	as("ops").do("POST", "/api/publish", map[string]string{"connId": "l1", "subject": "al.x", "payload": `{"t": 40}`}, nil)
	var pushed []any
	for len(pushed) == 0 {
		pushed, _ = readEvent(t, sock, "alerts")["events"].([]any)
	}
	const neutral = "the notification could not be sent"
	if got := pushed[0].(map[string]any)["webhookError"]; got != neutral {
		t.Errorf("eve's socket says %v", got)
	}
	read := func(who, path string) string {
		var got json.RawMessage
		if st := as(who).do("GET", path, nil, &got); st != 200 {
			t.Fatalf("%s: %s: %d", who, path, st)
		}
		return string(got)
	}
	for _, who := range []string{"eve", "lab"} {
		if got := read(who, "/api/alerts/rules"); !strings.Contains(got, "Hot") || strings.Contains(got, "s3cr3t") {
			t.Errorf("%s reads the rules %s", who, got)
		}
		if got := read(who, "/api/settings"); strings.Contains(got, "s3cr3t") || strings.Contains(got, "ne.alerts.v1") {
			t.Errorf("%s reads the settings %s", who, got)
		}
		if got := read(who, "/api/alerts/events"); !strings.Contains(got, neutral) || strings.Contains(got, "webhook:") {
			t.Errorf("%s reads the log %s", who, got)
		}
	}
	if got := read("ops", "/api/alerts/rules"); !strings.Contains(got, hook) {
		t.Errorf("ops reads the rules %s", got)
	}
	if got := read("ops", "/api/alerts/events"); !strings.Contains(got, "webhook: ") {
		t.Errorf("ops reads the log %s", got)
	}
}

// mustBcrypt hashes at the lowest cost: every request of the test checks
// it, and the race detector makes the default cost take seconds.
func mustBcrypt(t *testing.T, pw string) string {
	t.Helper()
	h, err := bcrypt.GenerateFromPassword([]byte(pw), bcrypt.MinCost)
	if err != nil {
		t.Fatal(err)
	}
	return string(h)
}
