package handler

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"time"

	"nats-explorer/internal/auth"
	"nats-explorer/internal/connection"
)

type ConnectionHandler struct {
	Store          *connection.Store
	Owners         Owners
	OnConnected    func(connID string, cfg connection.Config)
	OnDisconnected func(connID string)
	// OnSubscriptionsChanged restarts the live feed with the new patterns.
	OnSubscriptionsChanged func(connID string, cfg connection.Config)
}

// SetSubscriptions answers PUT /api/connections/{connId}/subscriptions with
// {"subscriptions": [...]} and switches the live feed of a connected server
// to the new patterns without reconnecting. An empty list means ">".
func (h *ConnectionHandler) SetSubscriptions(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Subscriptions []string `json:"subscriptions"`
	}
	if err := decodeBody(r, &body); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	subs, err := normalizeSubjects(body.Subscriptions)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	connID := urlParam(r, "connId")
	cfg, err := h.Store.SetSubscriptions(connID, subs)
	if err != nil {
		writeError(w, http.StatusNotFound, err.Error())
		return
	}
	if h.OnSubscriptionsChanged != nil {
		h.OnSubscriptionsChanged(connID, cfg)
	}
	writeJSON(w, map[string]interface{}{"success": true, "status": h.Store.GetStatus(connID)})
}

// normalizeSubjects trims, de-duplicates and validates subject patterns.
func normalizeSubjects(in []string) ([]string, error) {
	out := make([]string, 0, len(in))
	seen := make(map[string]bool)
	for _, s := range in {
		s = strings.TrimSpace(s)
		if s == "" || seen[s] {
			continue
		}
		if strings.ContainsAny(s, " \t\r\n") {
			return nil, fmt.Errorf("subject %q must not contain whitespace", s)
		}
		for _, tok := range strings.Split(s, ".") {
			if tok == "" {
				return nil, fmt.Errorf("subject %q has an empty token", s)
			}
		}
		if i := strings.Index(s, ">"); i >= 0 && i != len(s)-1 {
			return nil, fmt.Errorf("subject %q: > is only allowed as the last token", s)
		}
		seen[s] = true
		out = append(out, s)
	}
	// An empty list stays empty. Handing back ">" would make the one
	// subscription nobody can afford on a busy cluster the only one that
	// cannot be removed, and a connection that listens to nothing is a
	// real thing to want: publishing, JetStream and KV need no feed.
	return out, nil
}

func (h *ConnectionHandler) Connect(w http.ResponseWriter, r *http.Request) {
	var cfg connection.Config
	if err := decodeBody(r, &cfg); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	if cfg.ID == "" {
		cfg.ID = generateID()
	}
	if cfg.Name == "" && len(cfg.Servers) > 0 {
		cfg.Name = cfg.Servers[0]
	}
	// Everyone who may see the connection reads its name, which may be its URL.
	cfg.Name = connection.Scrub(cfg.Name, append([]string{cfg.Name}, cfg.Servers...))
	// A new connection is judged by the name it will have, and must not
	// take the place of one the account may not see, open or closed: what
	// was recorded under the id would become readable with it.
	id := auth.FromContext(r.Context())
	if !id.AllowsConn(cfg.ID, cfg.Name) {
		writeError(w, http.StatusForbidden, "this account may not open a connection named "+cfg.Name)
		return
	}
	mine, err := h.Owners.Take(id, cfg.ID, cfg.Name)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if !mine {
		writeError(w, http.StatusForbidden, "this account may not open a connection with the id "+cfg.ID+": it belongs to another one")
		return
	}

	// Stop the old subscription manager first if this id is being replaced.
	if _, exists := h.Store.Get(cfg.ID); exists && h.OnDisconnected != nil {
		h.OnDisconnected(cfg.ID)
	}

	managed, err := h.Store.Connect(cfg)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}

	if h.OnConnected != nil {
		h.OnConnected(managed.ID, cfg)
	}

	writeJSON(w, map[string]interface{}{
		"success": true,
		"id":      cfg.ID,
		"status":  h.Store.GetStatus(cfg.ID),
	})
}

func (h *ConnectionHandler) Disconnect(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ConnID string `json:"connId"`
	}
	decodeBody(r, &body)
	if body.ConnID == "" {
		writeError(w, http.StatusBadRequest, "connId required")
		return
	}
	if !MayUse(h.Store, r, body.ConnID) {
		writeError(w, http.StatusForbidden, "this account may not use the connection "+body.ConnID)
		return
	}

	if h.OnDisconnected != nil {
		h.OnDisconnected(body.ConnID)
	}

	if err := h.Store.Disconnect(body.ConnID); err != nil {
		writeError(w, http.StatusNotFound, err.Error())
		return
	}
	writeJSON(w, map[string]bool{"success": true})
}

func (h *ConnectionHandler) DisconnectAll(w http.ResponseWriter, r *http.Request) {
	h.Store.DisconnectAll()
	writeJSON(w, map[string]bool{"success": true})
}

// Log answers the connection log: what happened to the connection's NATS
// connections, oldest first, also after it was disconnected.
func (h *ConnectionHandler) Log(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, h.Store.Log(urlParam(r, "connId")))
}

func (h *ConnectionHandler) ListConnections(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, VisibleStatuses(h.Store, r))
}

func (h *ConnectionHandler) Status(w http.ResponseWriter, r *http.Request) {
	connID := r.URL.Query().Get("connId")
	if connID != "" {
		writeJSON(w, h.Store.GetStatus(connID))
	} else {
		writeJSON(w, VisibleStatuses(h.Store, r))
	}
}

// ServerInfo returns what the client library knows about the server it is
// connected to, plus a JetStream availability probe and client-side stats.
func (h *ConnectionHandler) ServerInfo(w http.ResponseWriter, r *http.Request) {
	connID := urlParam(r, "connId")
	nc, err := h.Store.GetNC(connID)
	if err != nil {
		writeError(w, http.StatusNotFound, err.Error())
		return
	}

	clientID, _ := nc.GetClientID()
	clientIP, _ := nc.GetClientIP()
	rtt, _ := nc.RTT()
	stats := nc.Stats()

	jsEnabled := false
	jsError := ""
	var jsAccount map[string]interface{}
	if js, err := jetStreamForConn(h.Store, connID, r.URL.Query().Get("domain")); err == nil {
		ctx, cancel := context.WithTimeout(r.Context(), 3*time.Second)
		defer cancel()
		if info, err := js.AccountInfo(ctx); err == nil {
			jsEnabled = true
			jsAccount = map[string]interface{}{
				"memory":     info.Memory,
				"storage":    info.Store,
				"streams":    info.Streams,
				"consumers":  info.Consumers,
				"maxMemory":  info.Limits.MaxMemory,
				"maxStorage": info.Limits.MaxStore,
				"domain":     info.Domain,
			}
		} else {
			jsError = err.Error()
		}
	}

	clientIPStr := ""
	if clientIP != nil {
		clientIPStr = clientIP.String()
	}

	writeJSON(w, map[string]interface{}{
		"connId":       connID,
		"serverName":   nc.ConnectedServerName(),
		"serverId":     nc.ConnectedServerId(),
		"version":      nc.ConnectedServerVersion(),
		"cluster":      nc.ConnectedClusterName(),
		"url":          connection.RedactURLs([]string{nc.ConnectedUrl()})[0],
		"addr":         nc.ConnectedAddr(),
		"maxPayload":   nc.MaxPayload(),
		"clientId":     clientID,
		"clientIp":     clientIPStr,
		"headers":      nc.HeadersSupported(),
		"authRequired": nc.AuthRequired(),
		"tlsRequired":  nc.TLSRequired(),
		"rttMs":        float64(rtt.Microseconds()) / 1000.0,
		"jetstream":    jsEnabled,
		"jetstreamErr": jsError,
		"jsAccount":    jsAccount,
		"connectUrls":  nc.DiscoveredServers(),
		"servers":      connection.RedactURLs(nc.Servers()),
		"stats": map[string]interface{}{
			"inMsgs":     stats.InMsgs,
			"outMsgs":    stats.OutMsgs,
			"inBytes":    stats.InBytes,
			"outBytes":   stats.OutBytes,
			"reconnects": stats.Reconnects,
		},
	})
}
