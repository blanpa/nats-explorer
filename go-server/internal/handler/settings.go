package handler

import (
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strings"

	"nats-explorer/internal/auth"
	"nats-explorer/internal/history"
	"nats-explorer/internal/settings"
)

// SettingsHandler exposes the file-backed settings store (desktop app or
// STORAGE_DIR). The browser mirrors these entries into its local storage.
type SettingsHandler struct {
	Store *settings.Store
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
		entries[settings.ConnectionsKey] = raw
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
		if serverOwned(key) {
			delete(entries, key)
		}
	}
	writeJSON(w, map[string]interface{}{"entries": entries})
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
		if connID, _ := saved(c); connID != "" && taken[connID] {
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
