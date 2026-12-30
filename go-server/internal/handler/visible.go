package handler

import (
	"net/http"

	"nats-explorer/internal/auth"
	"nats-explorer/internal/connection"
	"nats-explorer/internal/history"
	"nats-explorer/internal/settings"
)

// VisibleStatuses is every connection the caller may see: all of them, or
// the ones an account narrowed to some names matches.
func VisibleStatuses(store *connection.Store, r *http.Request) []connection.Status {
	all := store.AllStatuses()
	id := auth.FromContext(r.Context())
	if !id.Restricted() {
		return all
	}
	out := make([]connection.Status, 0, len(all))
	for _, st := range all {
		if id.AllowsConn(st.ID, st.Name) {
			out = append(out, st)
		}
	}
	return out
}

// MayUse says whether the caller may use one connection.
func MayUse(store *connection.Store, r *http.Request, connID string) bool {
	id := auth.FromContext(r.Context())
	if !id.Restricted() {
		return true
	}
	return id.AllowsConn(connID, store.GetStatus(connID).Name)
}

// Owners knows whose a connection id is, also while it is closed.
type Owners struct {
	Store    *connection.Store
	History  *history.Tee
	Settings *settings.Store // nil without saved connections
}

// mayTake says whether an account may use a connection id for a connection
// of its own: not when it is open, saved or recorded under a name the
// account may not see.
func (o Owners) mayTake(id auth.Identity, connID string) (func(owner string, recorded bool) bool, error) {
	open := o.Store.GetStatus(connID).Name
	savedName, isSaved := "", false
	if o.Settings != nil {
		if raw, ok := o.Settings.Get(settings.ConnectionsKey); ok {
			mine, others, err := splitConnections(id, raw)
			if err != nil {
				return nil, err
			}
			for _, c := range append(others, mine...) {
				if cid, name := saved(c); cid == connID {
					savedName, isSaved = name, true
					break
				}
			}
		}
	}
	return func(owner string, recorded bool) bool {
		if open != "" && !id.AllowsConn(connID, open) || isSaved && !id.AllowsConn(connID, savedName) {
			return false
		}
		// Recorded before names were kept: only the saved name can say.
		if owner == "" && recorded {
			return isSaved || id.AllowsConn(connID, "")
		}
		return owner == "" || id.AllowsConn(connID, owner)
	}, nil
}

// MayTake asks without taking it.
func (o Owners) MayTake(id auth.Identity, connID string) (bool, error) {
	if !id.Restricted() {
		return true, nil
	}
	may, err := o.mayTake(id, connID)
	if err != nil {
		return false, err
	}
	owner, recorded, err := o.History.Owner(connID)
	return err == nil && may(owner, recorded), err
}

// Take notes the name a connection is opened under, if the account may.
func (o Owners) Take(id auth.Identity, connID, name string) (bool, error) {
	if !id.Restricted() {
		return o.History.Claim(connID, name, nil)
	}
	may, err := o.mayTake(id, connID)
	if err != nil {
		return false, err
	}
	return o.History.Claim(connID, name, may)
}
