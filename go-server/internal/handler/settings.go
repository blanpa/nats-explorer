package handler

import (
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strings"

	"nats-explorer/internal/alerts"
	"nats-explorer/internal/auth"
	"nats-explorer/internal/connection"
	"nats-explorer/internal/history"
	"nats-explorer/internal/settings"
)

// SettingsHandler exposes the file-backed settings store (desktop app or
// STORAGE_DIR). The browser mirrors these entries into its local storage.
type SettingsHandler struct {
	Store  *settings.Store
	Owners Owners
}

// serverOwned are the entries that are not the browser's: the sessions and
// the personal tokens, which whoever reads them could use or forge.
func serverOwned(key string) bool { return strings.HasPrefix(key, auth.SettingsPrefix) }

const maxSettingBytes = 4 << 20

// installationWide are the entries that say what the server does for
// everybody. An account narrowed to some connections does not write them;
// they have an API of their own.
func installationWide(key string) bool {
	return key == history.SettingsKey || strings.HasPrefix(key, "ne.alerts.") || strings.HasPrefix(key, "ne.schemas.")
}

// All answers the entries the caller may see: the credentials of the saved
// connections go to admins, and an account narrowed to some connections
// gets only those.
func (h *SettingsHandler) All(w http.ResponseWriter, r *http.Request) {
	id := auth.FromContext(r.Context())
	entries, err := h.Store.All()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if raw, ok := h.Store.Get(settings.ConnectionsKey); ok && id.Role != auth.RoleAdmin {
		if entries[settings.ConnectionsKey], err = withoutURLSecrets(raw); err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
	}
	if raw, ok := entries[settings.ConnectionsKey]; ok && id.Restricted() {
		mine, _, err := splitConnections(id, raw)
		if err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		entries[settings.ConnectionsKey], _ = json.Marshal(mine)
	}
	for key := range entries {
		// The rules name where alerts are sent, and a webhook URL is a key.
		if serverOwned(key) || key == alerts.SettingsKey && !id.RunsServer() {
			delete(entries, key)
		}
	}
	writeJSON(w, map[string]interface{}{"entries": entries})
}

// withoutURLSecrets takes the passwords and tokens in the URLs of saved
// connections (nats://user:secret@host) out of them, wherever they are
// repeated: a connection may be named after its URL. The store itself only
// sets the credential fields apart.
func withoutURLSecrets(raw json.RawMessage) (json.RawMessage, error) {
	var all []map[string]any
	if err := json.Unmarshal(raw, &all); err != nil {
		return nil, err
	}
	for _, c := range all {
		var urls []string
		eachText(c, func(key, text string) string {
			if isURL(key, text) {
				urls = append(urls, text)
			}
			return text
		})
		scrub := connection.Scrubber(urls)
		eachText(c, func(key, text string) string {
			text = scrub.Replace(text)
			if isURL(key, text) {
				text = connection.RedactURLs([]string{text})[0]
			}
			return text
		})
	}
	return json.Marshal(all)
}

// isURL: a server is an address also without a scheme.
func isURL(key, text string) bool {
	return strings.EqualFold(key, "servers") || strings.Contains(text, "://")
}

// eachText replaces every text of a saved connection, in lists too.
func eachText(c map[string]any, replace func(key, text string) string) {
	for key, v := range c {
		switch v := v.(type) {
		case string:
			c[key] = replace(key, v)
		case []any:
			for i, item := range v {
				if text, ok := item.(string); ok {
					v[i] = replace(key, text)
				}
			}
		}
	}
}

// splitConnections parts saved connections into those an account may use
// and the others.
func splitConnections(id auth.Identity, raw json.RawMessage) (mine, others []json.RawMessage, err error) {
	var all []json.RawMessage
	if err := json.Unmarshal(raw, &all); err != nil {
		return nil, nil, err
	}
	mine = []json.RawMessage{}
	for _, c := range all {
		if connID, name := saved(c); id.AllowsConn(connID, name) {
			mine = append(mine, c)
		} else {
			others = append(others, c)
		}
	}
	return mine, others, nil
}

// narrowed is what an account narrowed to some connections stores when it
// saves its list: the connections it does not see stay as they are.
func (h *SettingsHandler) narrowed(id auth.Identity, raw json.RawMessage) (json.RawMessage, error) {
	mine, foreign, err := splitConnections(id, raw)
	if err != nil {
		return nil, err
	}
	if len(foreign) > 0 {
		return nil, errors.New("this account may not save a connection under that name")
	}
	stored, err := h.Store.All()
	if err != nil {
		return nil, err
	}
	var hidden []json.RawMessage
	if old, ok := stored[settings.ConnectionsKey]; ok {
		if _, hidden, err = splitConnections(id, old); err != nil {
			return nil, err
		}
	}
	taken := map[string]bool{}
	for _, c := range hidden {
		connID, _ := saved(c)
		taken[connID] = true
	}
	for _, c := range mine {
		if ambiguous(c) {
			return nil, errors.New("a connection needs an id, and only one")
		}
		connID, _ := saved(c)
		// Connecting at start opens it without asking who saved it.
		free, err := h.Owners.MayTake(id, connID)
		if err != nil {
			return nil, err
		}
		if taken[connID] || !free {
			return nil, errors.New("this account may not replace that connection")
		}
	}
	return json.Marshal(append(mine, hidden...))
}

// saved reads the id and the name of a saved connection by the exact names
// the store uses: a struct would also take "ID" for "id".
func saved(c json.RawMessage) (id, name string) {
	var fields map[string]json.RawMessage
	json.Unmarshal(c, &fields)
	json.Unmarshal(fields["id"], &id)
	json.Unmarshal(fields["name"], &name)
	return id, name
}

// ambiguous says whether a saved connection has no id, or spells one of the
// fields the check goes by a second way: connecting at start reads it into a
// struct, which takes "ID" for "id".
func ambiguous(c json.RawMessage) bool {
	var fields map[string]json.RawMessage
	json.Unmarshal(c, &fields)
	for key := range fields {
		for _, name := range []string{"id", "name"} {
			if key != name && strings.EqualFold(key, name) {
				return true
			}
		}
	}
	id, _ := saved(c)
	return id == ""
}

func (h *SettingsHandler) Put(w http.ResponseWriter, r *http.Request) {
	key, id := urlParam(r, "key"), auth.FromContext(r.Context())
	if serverOwned(key) {
		writeError(w, http.StatusForbidden, "this entry belongs to the server")
		return
	}
	if id.Restricted() && installationWide(key) {
		writeError(w, http.StatusForbidden, "this account may not change what holds for every connection")
		return
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, maxSettingBytes+1))
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if len(body) > maxSettingBytes {
		writeError(w, http.StatusRequestEntityTooLarge, "setting too large")
		return
	}
	if id.Restricted() && key == settings.ConnectionsKey {
		if body, err = h.narrowed(id, body); err != nil {
			writeError(w, http.StatusForbidden, err.Error())
			return
		}
	}
	if err := h.Store.Set(key, json.RawMessage(body)); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	writeJSON(w, map[string]bool{"success": true})
}

func (h *SettingsHandler) Delete(w http.ResponseWriter, r *http.Request) {
	key := urlParam(r, "key")
	if serverOwned(key) {
		writeError(w, http.StatusForbidden, "this entry belongs to the server")
		return
	}
	if auth.FromContext(r.Context()).Restricted() && (installationWide(key) || key == settings.ConnectionsKey) {
		writeError(w, http.StatusForbidden, "this account may not change what holds for every connection")
		return
	}
	if err := h.Store.Delete(key); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	writeJSON(w, map[string]bool{"success": true})
}
