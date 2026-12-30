package history

import (
	"database/sql"
	"errors"
	"log"
)

// What is recorded belongs to a connection by its id, and an account may be
// narrowed to connections by their name. The name a connection was last
// opened under therefore stays known after it is closed, in the database
// also after a restart: opening the id again under another name must not
// hand its history to somebody it was hidden from.

// Owner is the name a connection was last opened under. recorded is true
// with an empty name when the database holds messages of the connection
// from before names were kept.
func (t *Tee) Owner(connID string) (name string, recorded bool, err error) {
	t.ownerMu.Lock()
	defer t.ownerMu.Unlock()
	return t.owner(connID)
}

func (t *Tee) owner(connID string) (name string, recorded bool, err error) {
	if name, ok := t.owners[connID]; ok {
		return name, true, nil
	}
	db := t.DB()
	if db == nil {
		return "", false, nil
	}
	err = db.db.QueryRow(`SELECT name FROM connections WHERE conn = ?`, connID).Scan(&name)
	if err == nil {
		return name, true, nil
	}
	if !errors.Is(err, sql.ErrNoRows) {
		return "", false, err
	}
	err = db.db.QueryRow(`SELECT EXISTS (SELECT 1 FROM messages WHERE conn = ?)`, connID).Scan(&recorded)
	return "", recorded, err
}

// Claim notes the name a connection is about to be opened under, unless may
// refuses the owner it had until now.
func (t *Tee) Claim(connID, name string, may func(owner string, recorded bool) bool) (bool, error) {
	t.ownerMu.Lock()
	defer t.ownerMu.Unlock()
	if may != nil {
		owner, recorded, err := t.owner(connID)
		if err != nil || !may(owner, recorded) {
			return false, err
		}
	}
	t.owners[connID] = name
	if db := t.DB(); db != nil {
		db.saveOwners(map[string]string{connID: name})
	}
	return true, nil
}

// SetDB installs db (nil detaches) and returns what was there before. The
// caller closes the old one.
func (t *Tee) SetDB(db *DB) *DB {
	t.ownerMu.Lock()
	defer t.ownerMu.Unlock()
	if db != nil {
		db.saveOwners(t.owners)
	}
	return t.db.Swap(db)
}

func (d *DB) saveOwners(owners map[string]string) {
	for connID, name := range owners {
		if _, err := d.db.Exec(`INSERT OR REPLACE INTO connections (conn, name) VALUES (?, ?)`, connID, name); err != nil {
			log.Printf("history db: the name of connection %s: %v", connID, err)
		}
	}
}
