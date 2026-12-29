package main

import (
	"encoding/json"
	"net"
	"net/http"
	"regexp"

	"nats-explorer/internal/auth"
	"nats-explorer/internal/connection"
)

// connInPath finds the connection a path names: /api/cluster/{id},
// /api/server/{id}, /api/monitoring/{id}/…, /api/connections/{id}/….
var connInPath = regexp.MustCompile(`^/api/(?:cluster|server|monitoring|connections)/([^/]+)`)

// restrictConnections refuses a request of an account narrowed to some
// connections when it names another one in the query or in the path, and
// the calls that act on every connection at once. A handler that takes the
// connection from its body asks handler.MayUse itself, on the value it
// goes on to use; the lists the API answers with are narrowed there too.
func restrictConnections(store *connection.Store, basePath string) func(http.Handler) http.Handler {
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			id := auth.FromContext(r.Context())
			if !id.Restricted() {
				next.ServeHTTP(w, r)
				return
			}
			refuse := func(msg string) {
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(http.StatusForbidden)
				json.NewEncoder(w).Encode(map[string]string{"error": msg})
			}
			path := r.URL.Path
			if len(basePath) > 0 && len(path) >= len(basePath) && path[:len(basePath)] == basePath {
				path = path[len(basePath):]
			}
			var named []string
			if c := r.URL.Query().Get("connId"); c != "" {
				named = append(named, c)
			}
			if m := connInPath.FindStringSubmatch(path); m != nil {
				named = append(named, m[1])
			}
			switch {
			case path == "/api/disconnect-all":
				refuse("this account may only disconnect its own connections, one at a time")
				return
			case path == "/api/history" && r.Method == http.MethodDelete && r.URL.Query().Get("connId") == "":
				refuse("this account may only clear the history of its own connections: name one")
				return
			case path == "/api/history/persistence" && r.Method != http.MethodGet:
				refuse("this account may not change what the server records for every connection")
				return
			}
			for _, c := range named {
				if !id.AllowsConn(c, store.GetStatus(c).Name) {
					refuse("this account may not use the connection " + c)
					return
				}
			}
			next.ServeHTTP(w, r)
		})
	}
}

// onlyTheApp guards the desktop app, which has no login: any page in the
// user's browser reaches its port. It answers only to a loopback address,
// which a site that points its own name there (DNS rebinding) does not ask
// for, and to no page but its own.
func onlyTheApp(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		name, _, err := net.SplitHostPort(r.Host)
		if err != nil {
			name = r.Host
		}
		origin := r.Header.Get("Origin")
		if name != "127.0.0.1" && name != "localhost" || origin != "" && origin != "http://"+r.Host {
			featureError(w, http.StatusForbidden, "only the app itself is answered")
			return
		}
		next.ServeHTTP(w, r)
	})
}
