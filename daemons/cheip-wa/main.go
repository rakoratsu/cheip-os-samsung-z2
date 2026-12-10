package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"image"
	_ "image/jpeg"
	_ "image/png"
	"io"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	qrcode "github.com/skip2/go-qrcode"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/appstate"
	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/store"
	"go.mau.fi/whatsmeow/store/sqlstore"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	"google.golang.org/protobuf/proto"
	_ "modernc.org/sqlite"
)

const listenAddr = "127.0.0.1:8781"

type NotifInfo struct {
	ID     string `json:"id"`
	ChatID string `json:"chat_id"`
	Title  string `json:"title"`
	Body   string `json:"body"`
	Kind   string `json:"kind,omitempty"`
	TS     int64  `json:"ts"`
}

type StatusResp struct {
	State         string     `json:"state"`
	SelfName      string     `json:"self_name"`
	SelfID        string     `json:"self_id"`
	PairCode      string     `json:"pair_code"`
	QRPath        string     `json:"qr_path"`
	Error         string     `json:"error"`
	UnreadTotal   int        `json:"unread_total"`
	ArchivedCount int        `json:"archived_count"`
	Rev           uint64     `json:"rev"`
	LatestNotif   *NotifInfo `json:"latest_notif,omitempty"`
}

type ChatRow struct {
	ID         string `json:"id"`
	Name       string `json:"name"`
	Last       string `json:"last"`
	When       string `json:"when"`
	TS         int64  `json:"ts"`
	Unread     int    `json:"unread"`
	IsGroup    bool   `json:"is_group"`
	Muted      bool   `json:"muted"`
	Pinned     bool   `json:"pinned"`
	Archived   bool   `json:"archived"`
	AvatarPath string `json:"avatar_path"`
	Typing     string `json:"typing"`
}

type MsgRow struct {
	ID          string `json:"id"`
	Sender      string `json:"sender"`
	SenderJID   string `json:"sender_jid"`
	Text        string `json:"text"`
	When        string `json:"when"`
	TS          int64  `json:"ts"`
	Out         bool   `json:"out"`
	MediaType   string `json:"media_type"`
	MediaPath   string `json:"media_path"`
	ThumbPath   string `json:"thumb_path"`
	CanDownload bool   `json:"can_download"`
	QuoteSender string `json:"quote_sender"`
	QuoteText   string `json:"quote_text"`
	Status      int    `json:"status"`
	Reactions   string `json:"reactions"`
	Deleted     bool   `json:"deleted"`
}

type typingInfo struct {
	Label   string
	Expires time.Time
}

type Daemon struct {
	dataDir   string
	cacheDir  string
	mediaDir  string
	avatarDir string
	qrPath    string

	mu          sync.RWMutex
	db          *sql.DB
	sessDB      *sql.DB
	container   *sqlstore.Container
	client      *whatsmeow.Client
	state       string
	selfName    string
	selfID      string
	pairCode    string
	lastErr     string
	latestNotif *NotifInfo
	qrCancel    context.CancelFunc
	rev         atomic.Uint64

	typingMu sync.RWMutex
	typing   map[string]typingInfo

	dlMu       sync.Mutex
	dlInFlight map[string]bool

	avCh   chan string
	avMu   sync.Mutex
	avSeen map[string]time.Time

	callMu   sync.Mutex
	callInfo map[string][2]string // callID -> [chatJID, callerName]
}

func envOr(k, def string) string {
	if v := strings.TrimSpace(os.Getenv(k)); v != "" {
		return v
	}
	return def
}

func homeDir() string {
	if h := os.Getenv("HOME"); h != "" {
		return h
	}
	return "/root"
}

func isNumericOrEmpty(s string) bool {
	s = strings.TrimSpace(s)
	if s == "" {
		return true
	}
	for _, r := range s {
		if (r < '0' || r > '9') && r != '+' && r != '-' && r != ' ' {
			return false
		}
	}
	return true
}

func isMutedVal(mutedUntil int64) bool {
	return mutedUntil < 0 || mutedUntil > time.Now().Unix()
}

func initChatsDB(path string) (*sql.DB, error) {
	dsn := "file:" + path + "?_pragma=journal_mode(WAL)&_pragma=busy_timeout(5000)&_pragma=synchronous(NORMAL)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	schema := `
CREATE TABLE IF NOT EXISTS chats (
	jid TEXT PRIMARY KEY,
	name TEXT NOT NULL DEFAULT '',
	last_text TEXT NOT NULL DEFAULT '',
	last_ts INTEGER NOT NULL DEFAULT 0,
	unread INTEGER NOT NULL DEFAULT 0,
	is_group INTEGER NOT NULL DEFAULT 0,
	muted_until INTEGER NOT NULL DEFAULT 0,
	pinned INTEGER NOT NULL DEFAULT 0,
	archived INTEGER NOT NULL DEFAULT 0,
	avatar_path TEXT NOT NULL DEFAULT '',
	lid_jid TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS messages (
	id TEXT PRIMARY KEY,
	chat_jid TEXT NOT NULL,
	sender TEXT NOT NULL DEFAULT '',
	sender_jid TEXT NOT NULL DEFAULT '',
	text TEXT NOT NULL DEFAULT '',
	ts INTEGER NOT NULL DEFAULT 0,
	is_out INTEGER NOT NULL DEFAULT 0,
	media_type TEXT NOT NULL DEFAULT '',
	media_path TEXT NOT NULL DEFAULT '',
	thumb_path TEXT NOT NULL DEFAULT '',
	media_proto BLOB,
	quote_id TEXT NOT NULL DEFAULT '',
	quote_sender TEXT NOT NULL DEFAULT '',
	quote_text TEXT NOT NULL DEFAULT '',
	status INTEGER NOT NULL DEFAULT 1,
	reactions TEXT NOT NULL DEFAULT '',
	deleted INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS reactions (
	msg_id TEXT NOT NULL,
	sender_jid TEXT NOT NULL,
	emoji TEXT NOT NULL,
	PRIMARY KEY (msg_id, sender_jid)
);
CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_jid, ts);
`
	if _, err := db.Exec(schema); err != nil {
		db.Close()
		return nil, err
	}
	// Idempotent column migrations for existing v1 databases
	migrations := []string{
		"ALTER TABLE chats ADD COLUMN muted_until INTEGER NOT NULL DEFAULT 0",
		"ALTER TABLE chats ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
		"ALTER TABLE chats ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
		"ALTER TABLE chats ADD COLUMN avatar_path TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE chats ADD COLUMN lid_jid TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN sender_jid TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN thumb_path TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN media_proto BLOB",
		"ALTER TABLE messages ADD COLUMN quote_id TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN quote_sender TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN quote_text TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN status INTEGER NOT NULL DEFAULT 1",
		"ALTER TABLE messages ADD COLUMN reactions TEXT NOT NULL DEFAULT ''",
		"ALTER TABLE messages ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0",
	}
	for _, m := range migrations {
		_, _ = db.Exec(m)
	}
	return db, nil
}

func (d *Daemon) bump() {
	d.rev.Add(1)
}

func (d *Daemon) setState(state, errMsg string) {
	d.mu.Lock()
	d.state = state
	d.lastErr = errMsg
	if state != "pairing" {
		d.pairCode = ""
	}
	d.mu.Unlock()
	d.bump()
}

func (d *Daemon) initClient() error {
	ctx := context.Background()
	sessPath := filepath.Join(d.dataDir, "session.db")
	dsn := "file:" + sessPath + "?_pragma=foreign_keys(1)&_pragma=journal_mode(WAL)&_pragma=busy_timeout(5000)"
	sdb, err := sql.Open("sqlite", dsn)
	if err != nil {
		return err
	}
	sdb.SetMaxOpenConns(1)

	wlog := waLog.Stdout("WA", "WARN", false)
	container := sqlstore.NewWithDB(sdb, "sqlite3", wlog)
	if err := container.Upgrade(ctx); err != nil {
		sdb.Close()
		return err
	}
	dev, err := container.GetFirstDevice(ctx)
	if err != nil {
		sdb.Close()
		return err
	}
	store.SetOSInfo("Cheip OS", [3]uint32{1, 0, 0})

	cli := whatsmeow.NewClient(dev, wlog)
	cli.EnableAutoReconnect = true
	cli.AutoTrustIdentity = true
	cli.AddEventHandler(d.onEvent)

	d.mu.Lock()
	d.sessDB = sdb
	d.container = container
	d.client = cli
	if cli.Store.ID != nil {
		d.selfID = cli.Store.ID.User
		d.selfName = cli.Store.PushName
		d.state = "connecting"
	} else {
		d.selfID = ""
		d.selfName = ""
		d.state = "logged_out"
	}
	d.mu.Unlock()
	d.bump()

	if cli.Store.ID != nil {
		go func(c *whatsmeow.Client) {
			for {
				d.mu.RLock()
				cur := d.client
				d.mu.RUnlock()
				if cur != c || c.Store.ID == nil {
					return
				}
				if c.IsConnected() {
					return
				}
				if err := c.Connect(); err == nil {
					return
				}
				d.setState("connecting", "Menunggu internet / menyambung WhatsApp…")
				time.Sleep(4 * time.Second)
			}
		}(cli)
	}
	return nil
}

// canonicalChatJID always prefers @s.whatsapp.net phone JID over @lid so 1 person = 1 chat room!
func (d *Daemon) canonicalChatJID(ctx context.Context, cli *whatsmeow.Client, chat types.JID, alt types.JID) (types.JID, types.JID) {
	chat = chat.ToNonAD()
	alt = alt.ToNonAD()
	if chat.IsEmpty() {
		return types.EmptyJID, types.EmptyJID
	}
	if chat.Server == types.GroupServer {
		return chat, types.EmptyJID
	}
	if chat.Server == types.HiddenUserServer {
		if !alt.IsEmpty() && alt.Server == types.DefaultUserServer {
			if cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
				_ = cli.Store.LIDs.PutLIDMapping(ctx, chat, alt)
			}
			d.mergeChat(chat.String(), alt.String())
			return alt, chat
		}
		if cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
			if pn, err := cli.Store.LIDs.GetPNForLID(ctx, chat); err == nil && !pn.IsEmpty() {
				pn = pn.ToNonAD()
				d.mergeChat(chat.String(), pn.String())
				return pn, chat
			}
		}
		d.mu.RLock()
		db := d.db
		d.mu.RUnlock()
		if db != nil {
			var existingPN string
			if db.QueryRow(`SELECT jid FROM chats WHERE lid_jid = ? LIMIT 1`, chat.String()).Scan(&existingPN) == nil && existingPN != "" {
				if pn, err := types.ParseJID(existingPN); err == nil {
					return pn.ToNonAD(), chat
				}
			}
		}
		return chat, chat
	}
	if chat.Server == types.DefaultUserServer {
		var lid types.JID
		if !alt.IsEmpty() && alt.Server == types.HiddenUserServer {
			lid = alt
			if cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
				_ = cli.Store.LIDs.PutLIDMapping(ctx, lid, chat)
			}
			d.mergeChat(lid.String(), chat.String())
		} else if cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
			if l, err := cli.Store.LIDs.GetLIDForPN(ctx, chat); err == nil && !l.IsEmpty() {
				lid = l.ToNonAD()
			}
		}
		return chat, lid
	}
	return chat, types.EmptyJID
}

// mergeChat folds duplicate @lid room into canonical @s.whatsapp.net room atomically.
func (d *Daemon) mergeChat(oldJID, newJID string) {
	if oldJID == "" || newJID == "" || oldJID == newJID {
		return
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return
	}
	var oldName, oldLast, oldAvatar string
	var oldTS, oldMuted int64
	var oldUnread, oldGroup, oldPin, oldArch int
	err := db.QueryRow(`
		SELECT name, last_text, last_ts, unread, is_group, muted_until, pinned, archived, avatar_path
		FROM chats WHERE jid = ?
	`, oldJID).Scan(&oldName, &oldLast, &oldTS, &oldUnread, &oldGroup, &oldMuted, &oldPin, &oldArch, &oldAvatar)
	if err != nil {
		// Nothing to merge; still remember lid_jid on target if target exists
		_, _ = db.Exec(`UPDATE chats SET lid_jid = ? WHERE jid = ? AND lid_jid = ''`, oldJID, newJID)
		return
	}

	// Move all messages from oldJID -> newJID without duplicating message IDs
	_, _ = db.Exec(`UPDATE OR IGNORE messages SET chat_jid = ? WHERE chat_jid = ?`, newJID, oldJID)
	_, _ = db.Exec(`DELETE FROM messages WHERE chat_jid = ?`, oldJID)

	var curName, curLast, curAvatar string
	var curTS, curMuted int64
	var curUnread, curGroup, curPin, curArch int
	err2 := db.QueryRow(`
		SELECT name, last_text, last_ts, unread, is_group, muted_until, pinned, archived, avatar_path
		FROM chats WHERE jid = ?
	`, newJID).Scan(&curName, &curLast, &curTS, &curUnread, &curGroup, &curMuted, &curPin, &curArch, &curAvatar)
	if err2 != nil {
		// Target row doesn't exist yet: rename old row to newJID and preserve lid_jid
		_, _ = db.Exec(`
			INSERT INTO chats(jid, name, last_text, last_ts, unread, is_group, muted_until, pinned, archived, avatar_path, lid_jid)
			VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		`, newJID, oldName, oldLast, oldTS, oldUnread, oldGroup, oldMuted, oldPin, oldArch, oldAvatar, oldJID)
		_, _ = db.Exec(`DELETE FROM chats WHERE jid = ?`, oldJID)
		return
	}

	// Merge both rows cleanly
	bestName := curName
	if isNumericOrEmpty(bestName) && !isNumericOrEmpty(oldName) {
		bestName = oldName
	}
	bestLast, bestTS := curLast, curTS
	if oldTS > curTS {
		bestLast, bestTS = oldLast, oldTS
	}
	bestMuted := curMuted
	if oldMuted < 0 || (bestMuted >= 0 && oldMuted > bestMuted) {
		bestMuted = oldMuted
	}
	bestPin := curPin
	if oldPin > bestPin {
		bestPin = oldPin
	}
	bestArch := curArch
	if oldArch > bestArch && oldTS >= curTS {
		bestArch = oldArch
	}
	bestUnread := curUnread
	if oldUnread > bestUnread {
		bestUnread = oldUnread
	}
	bestAvatar := curAvatar
	if bestAvatar == "" {
		bestAvatar = oldAvatar
	}
	_, _ = db.Exec(`
		UPDATE chats SET
			name = ?, last_text = ?, last_ts = ?, unread = ?,
			muted_until = ?, pinned = ?, archived = ?, avatar_path = ?, lid_jid = ?
		WHERE jid = ?
	`, bestName, bestLast, bestTS, bestUnread, bestMuted, bestPin, bestArch, bestAvatar, oldJID, newJID)
	_, _ = db.Exec(`DELETE FROM chats WHERE jid = ?`, oldJID)
}

func bestContactName(info types.ContactInfo) string {
	if s := strings.TrimSpace(info.FullName); s != "" {
		return s
	}
	if s := strings.TrimSpace(info.FirstName); s != "" {
		return s
	}
	if s := strings.TrimSpace(info.BusinessName); s != "" {
		return s
	}
	if s := strings.TrimSpace(info.PushName); s != "" {
		return s
	}
	return ""
}

func (d *Daemon) resolveName(ctx context.Context, jid types.JID, fallback string) string {
	jid = jid.ToNonAD()
	d.mu.RLock()
	cli := d.client
	db := d.db
	d.mu.RUnlock()

	if cli != nil && cli.Store != nil {
		if jid.Server == types.GroupServer {
			if db != nil {
				var nm string
				if db.QueryRow(`SELECT name FROM chats WHERE jid = ?`, jid.String()).Scan(&nm) == nil && !isNumericOrEmpty(nm) {
					return nm
				}
			}
			gctx, cancel := context.WithTimeout(ctx, 4*time.Second)
			gi, err := cli.GetGroupInfo(gctx, jid)
			cancel()
			if err == nil && gi != nil && strings.TrimSpace(gi.Name) != "" {
				return strings.TrimSpace(gi.Name)
			}
		} else if cli.Store.Contacts != nil {
			// Try canonical PN first, then original JID, then LID
			candidates := []types.JID{jid}
			if jid.Server == types.HiddenUserServer && cli.Store.LIDs != nil {
				if pn, err := cli.Store.LIDs.GetPNForLID(ctx, jid); err == nil && !pn.IsEmpty() {
					candidates = append([]types.JID{pn.ToNonAD()}, candidates...)
				}
			} else if jid.Server == types.DefaultUserServer && cli.Store.LIDs != nil {
				if lid, err := cli.Store.LIDs.GetLIDForPN(ctx, jid); err == nil && !lid.IsEmpty() {
					candidates = append(candidates, lid.ToNonAD())
				}
			}
			for _, cj := range candidates {
				if info, err := cli.Store.Contacts.GetContact(ctx, cj); err == nil && info.Found {
					if nm := bestContactName(info); nm != "" {
						return nm
					}
				}
			}
		}
	}
	if !isNumericOrEmpty(fallback) {
		return strings.TrimSpace(fallback)
	}
	if db != nil {
		var nm string
		if db.QueryRow(`SELECT name FROM chats WHERE jid = ?`, jid.String()).Scan(&nm) == nil && !isNumericOrEmpty(nm) {
			return nm
		}
	}
	if fallback != "" {
		return fallback
	}
	return jid.User
}

func unwrapMessage(m *waE2E.Message) *waE2E.Message {
	for i := 0; i < 6 && m != nil; i++ {
		switch {
		case m.GetEphemeralMessage().GetMessage() != nil:
			m = m.GetEphemeralMessage().GetMessage()
		case m.GetViewOnceMessage().GetMessage() != nil:
			m = m.GetViewOnceMessage().GetMessage()
		case m.GetViewOnceMessageV2().GetMessage() != nil:
			m = m.GetViewOnceMessageV2().GetMessage()
		case m.GetViewOnceMessageV2Extension().GetMessage() != nil:
			m = m.GetViewOnceMessageV2Extension().GetMessage()
		case m.GetDocumentWithCaptionMessage().GetMessage() != nil:
			m = m.GetDocumentWithCaptionMessage().GetMessage()
		case m.GetEditedMessage().GetMessage() != nil:
			m = m.GetEditedMessage().GetMessage()
		default:
			return m
		}
	}
	return m
}

type extractedMsg struct {
	text         string
	mediaType    string
	dl           whatsmeow.DownloadableMessage
	ext          string
	thumb        []byte
	rawMediaMsg  *waE2E.Message
	autoDownload bool
	quoteID      string
	quotePart    string
	quoteText    string
}

func shortQuoteSummary(qm *waE2E.Message) string {
	qm = unwrapMessage(qm)
	if qm == nil {
		return ""
	}
	if s := strings.TrimSpace(qm.GetConversation()); s != "" {
		return s
	}
	if ext := qm.GetExtendedTextMessage(); ext != nil && strings.TrimSpace(ext.GetText()) != "" {
		return strings.TrimSpace(ext.GetText())
	}
	if img := qm.GetImageMessage(); img != nil {
		if c := strings.TrimSpace(img.GetCaption()); c != "" {
			return "[Foto] " + c
		}
		return "[Foto]"
	}
	if vid := qm.GetVideoMessage(); vid != nil {
		if c := strings.TrimSpace(vid.GetCaption()); c != "" {
			return "[Video] " + c
		}
		return "[Video]"
	}
	if qm.GetAudioMessage() != nil {
		return "[Voice Note]"
	}
	if qm.GetStickerMessage() != nil {
		return "[Stiker]"
	}
	if doc := qm.GetDocumentMessage(); doc != nil {
		if fn := doc.GetFileName(); fn != "" {
			return "[Dokumen] " + fn
		}
		return "[Dokumen]"
	}
	return "[Pesan]"
}

func fillContext(out *extractedMsg, ci *waE2E.ContextInfo) {
	if ci == nil {
		return
	}
	if sid := ci.GetStanzaID(); sid != "" {
		out.quoteID = sid
		out.quotePart = ci.GetParticipant()
		out.quoteText = shortQuoteSummary(ci.GetQuotedMessage())
	}
}

func extractMsgContent(raw *waE2E.Message) extractedMsg {
	var out extractedMsg
	m := unwrapMessage(raw)
	if m == nil {
		return out
	}
	if s := strings.TrimSpace(m.GetConversation()); s != "" {
		out.text = s
		return out
	}
	if ext := m.GetExtendedTextMessage(); ext != nil {
		fillContext(&out, ext.GetContextInfo())
		if s := strings.TrimSpace(ext.GetText()); s != "" {
			out.text = s
			return out
		}
	}
	if img := m.GetImageMessage(); img != nil {
		fillContext(&out, img.GetContextInfo())
		capTxt := strings.TrimSpace(img.GetCaption())
		out.text = capTxt
		if out.text == "" {
			out.text = "[Foto]"
		}
		out.mediaType = "image"
		out.thumb = img.GetJPEGThumbnail()
		out.rawMediaMsg = &waE2E.Message{ImageMessage: img}
		out.dl = img
		out.ext = ".jpg"
		if strings.Contains(img.GetMimetype(), "png") {
			out.ext = ".png"
		} else if strings.Contains(img.GetMimetype(), "webp") {
			out.ext = ".webp"
		}
		if img.GetFileLength() <= 6*1024*1024 {
			out.autoDownload = true
		}
		return out
	}
	if stk := m.GetStickerMessage(); stk != nil {
		fillContext(&out, stk.GetContextInfo())
		out.text = "[Stiker]"
		out.mediaType = "sticker"
		out.rawMediaMsg = &waE2E.Message{StickerMessage: stk}
		out.dl = stk
		out.ext = ".webp"
		if !stk.GetIsAnimated() {
			out.autoDownload = true
		}
		return out
	}
	if aud := m.GetAudioMessage(); aud != nil {
		fillContext(&out, aud.GetContextInfo())
		secs := aud.GetSeconds()
		if secs > 0 {
			out.text = fmt.Sprintf("[Voice Note %d:%02d]", secs/60, secs%60)
		} else {
			out.text = "[Voice Note]"
		}
		out.mediaType = "audio"
		out.rawMediaMsg = &waE2E.Message{AudioMessage: aud}
		out.dl = aud
		out.ext = ".ogg"
		if aud.GetFileLength() <= 4*1024*1024 {
			out.autoDownload = true
		}
		return out
	}
	if vid := m.GetVideoMessage(); vid != nil {
		fillContext(&out, vid.GetContextInfo())
		capTxt := strings.TrimSpace(vid.GetCaption())
		if capTxt != "" {
			out.text = "[Video] " + capTxt
		} else {
			out.text = "[Video]"
		}
		out.mediaType = "video"
		out.thumb = vid.GetJPEGThumbnail()
		out.rawMediaMsg = &waE2E.Message{VideoMessage: vid}
		out.dl = vid
		out.ext = ".mp4"
		return out
	}
	if doc := m.GetDocumentMessage(); doc != nil {
		fillContext(&out, doc.GetContextInfo())
		name := strings.TrimSpace(doc.GetFileName())
		if name == "" {
			name = strings.TrimSpace(doc.GetTitle())
		}
		if name == "" {
			name = "Dokumen"
		}
		out.text = "[Dokumen] " + name
		out.mediaType = "file"
		out.rawMediaMsg = &waE2E.Message{DocumentMessage: doc}
		out.dl = doc
		ext := filepath.Ext(name)
		if ext == "" || len(ext) > 8 {
			ext = ".bin"
		}
		out.ext = ext
		return out
	}
	if loc := m.GetLocationMessage(); loc != nil {
		out.text = fmt.Sprintf("[Lokasi %.5f, %.5f]", loc.GetDegreesLatitude(), loc.GetDegreesLongitude())
		return out
	}
	if c := m.GetContactMessage(); c != nil {
		out.text = "[Kontak] " + c.GetDisplayName()
		return out
	}
	if p := m.GetPollCreationMessage(); p != nil {
		out.text = "[Polling] " + p.GetName()
		return out
	}
	return out
}

func (d *Daemon) saveThumb(msgID string, thumb []byte) string {
	if len(thumb) < 32 || msgID == "" {
		return ""
	}
	dst := filepath.Join(d.mediaDir, sanitizeID(msgID)+"_thumb.jpg")
	if _, err := os.Stat(dst); err == nil {
		return dst
	}
	if os.WriteFile(dst, thumb, 0600) == nil {
		return dst
	}
	return ""
}

func (d *Daemon) saveMessage(
	chatJID, lidJID, chatName string, isGroup bool,
	msgID, sender, senderJID, text string, ts int64, isOut bool,
	mediaType, mediaPath, thumbPath string, mediaProto []byte,
	quoteID, quoteSender, quoteText string,
	status int, incUnread bool,
) {
	if chatJID == "" || chatJID == "status@broadcast" || strings.HasSuffix(chatJID, "@newsletter") {
		return
	}
	if text == "" {
		return
	}
	if msgID == "" {
		msgID = fmt.Sprintf("%s-%d", chatJID, ts)
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return
	}

	outInt := 0
	if isOut {
		outInt = 1
	}
	grpInt := 0
	if isGroup {
		grpInt = 1
	}
	_, _ = db.Exec(`
		INSERT INTO messages(
			id, chat_jid, sender, sender_jid, text, ts, is_out,
			media_type, media_path, thumb_path, media_proto,
			quote_id, quote_sender, quote_text, status
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET
			chat_jid = excluded.chat_jid,
			sender = CASE WHEN excluded.sender != '' THEN excluded.sender ELSE messages.sender END,
			sender_jid = CASE WHEN excluded.sender_jid != '' THEN excluded.sender_jid ELSE messages.sender_jid END,
			media_path = CASE WHEN excluded.media_path != '' THEN excluded.media_path ELSE messages.media_path END,
			thumb_path = CASE WHEN excluded.thumb_path != '' THEN excluded.thumb_path ELSE messages.thumb_path END,
			media_proto = CASE WHEN excluded.media_proto IS NOT NULL THEN excluded.media_proto ELSE messages.media_proto END,
			quote_sender = CASE WHEN excluded.quote_sender != '' THEN excluded.quote_sender ELSE messages.quote_sender END,
			quote_text = CASE WHEN excluded.quote_text != '' THEN excluded.quote_text ELSE messages.quote_text END
	`, msgID, chatJID, sender, senderJID, text, ts, outInt,
		mediaType, mediaPath, thumbPath, mediaProto,
		quoteID, quoteSender, quoteText, status)

	unreadInc := 0
	if incUnread && !isOut {
		unreadInc = 1
	}
	lastPreview := text
	if mediaType == "image" && !strings.HasPrefix(lastPreview, "[Foto]") {
		lastPreview = "[Foto] " + lastPreview
	}
	_, _ = db.Exec(`
		INSERT INTO chats(jid, name, last_text, last_ts, unread, is_group, lid_jid)
		VALUES (?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(jid) DO UPDATE SET
			name = CASE
				WHEN excluded.name != '' AND (
					chats.name = '' OR
					chats.name = substr(chats.jid, 1, instr(chats.jid, '@') - 1) OR
					(glob('[0-9+-]*', chats.name) AND NOT glob('*[^0-9+-]*', chats.name))
				) THEN excluded.name
				ELSE chats.name
			END,
			last_text = CASE WHEN excluded.last_ts >= chats.last_ts THEN excluded.last_text ELSE chats.last_text END,
			last_ts = CASE WHEN excluded.last_ts >= chats.last_ts THEN excluded.last_ts ELSE chats.last_ts END,
			unread = chats.unread + excluded.unread,
			is_group = CASE WHEN excluded.is_group = 1 THEN 1 ELSE chats.is_group END,
			lid_jid = CASE WHEN excluded.lid_jid != '' THEN excluded.lid_jid ELSE chats.lid_jid END
	`, chatJID, chatName, lastPreview, ts, unreadInc, grpInt, lidJID)
}

func (d *Daemon) updateMediaPath(msgID, path string) {
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db != nil {
		_, _ = db.Exec(`UPDATE messages SET media_path = ? WHERE id = ?`, path, msgID)
		d.bump()
	}
}

func (d *Daemon) downloadMediaByID(msgID string) (string, error) {
	if msgID == "" {
		return "", errors.New("missing msg id")
	}
	d.dlMu.Lock()
	if d.dlInFlight[msgID] {
		d.dlMu.Unlock()
		return "", nil
	}
	d.dlInFlight[msgID] = true
	d.dlMu.Unlock()
	defer func() {
		d.dlMu.Lock()
		delete(d.dlInFlight, msgID)
		d.dlMu.Unlock()
	}()

	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if db == nil || cli == nil {
		return "", errors.New("client belum siap")
	}
	var existing, mtype string
	var blob []byte
	if err := db.QueryRow(`SELECT media_path, media_type, media_proto FROM messages WHERE id = ?`, msgID).Scan(&existing, &mtype, &blob); err != nil {
		return "", err
	}
	if existing != "" {
		if _, err := os.Stat(existing); err == nil {
			return existing, nil
		}
	}
	if len(blob) == 0 {
		return "", errors.New("media lama belum tersimpan (hanya foto baru/setelah sync)")
	}
	var wm waE2E.Message
	if err := proto.Unmarshal(blob, &wm); err != nil {
		return "", err
	}
	em := extractMsgContent(&wm)
	if em.dl == nil {
		return "", errors.New("tidak ada media yang bisa diunduh")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	data, err := cli.Download(ctx, em.dl)
	if err != nil {
		return "", err
	}
	if len(data) == 0 {
		return "", errors.New("file kosong")
	}
	ext := em.ext
	if ext == "" {
		ext = ".bin"
	}
	dst := filepath.Join(d.mediaDir, sanitizeID(msgID)+ext)
	if err := os.WriteFile(dst, data, 0600); err != nil {
		return "", err
	}
	d.updateMediaPath(msgID, dst)
	return dst, nil
}

func (d *Daemon) applyReaction(msgID, senderJID, emoji string) {
	if msgID == "" {
		return
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return
	}
	if strings.TrimSpace(emoji) == "" {
		_, _ = db.Exec(`DELETE FROM reactions WHERE msg_id = ? AND sender_jid = ?`, msgID, senderJID)
	} else {
		_, _ = db.Exec(`
			INSERT INTO reactions(msg_id, sender_jid, emoji) VALUES (?, ?, ?)
			ON CONFLICT(msg_id, sender_jid) DO UPDATE SET emoji = excluded.emoji
		`, msgID, senderJID, emoji)
	}
	rows, err := db.Query(`SELECT emoji, COUNT(*) FROM reactions WHERE msg_id = ? GROUP BY emoji ORDER BY COUNT(*) DESC LIMIT 4`, msgID)
	if err != nil {
		return
	}
	defer rows.Close()
	var parts []string
	for rows.Next() {
		var em string
		var cnt int
		if rows.Scan(&em, &cnt) == nil {
			if cnt > 1 {
				parts = append(parts, fmt.Sprintf("%s %d", em, cnt))
			} else {
				parts = append(parts, em)
			}
		}
	}
	_, _ = db.Exec(`UPDATE messages SET reactions = ? WHERE id = ?`, strings.Join(parts, " "), msgID)
	d.bump()
}

func (d *Daemon) applyRevoke(msgID string) {
	if msgID == "" {
		return
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return
	}
	_, _ = db.Exec(`
		UPDATE messages
		SET deleted = 1, text = 'Pesan ini telah dihapus', media_type = '', media_path = '', thumb_path = '', media_proto = NULL
		WHERE id = ?
	`, msgID)
	d.bump()
}

func (d *Daemon) isChatSilent(chatJID string) bool {
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return false
	}
	var mutedUntil int64
	var archived int
	if db.QueryRow(`SELECT muted_until, archived FROM chats WHERE jid = ?`, chatJID).Scan(&mutedUntil, &archived) == nil {
		return archived != 0 || isMutedVal(mutedUntil)
	}
	return false
}

func (d *Daemon) queueAvatar(jid string) {
	if jid == "" {
		return
	}
	d.avMu.Lock()
	if last, ok := d.avSeen[jid]; ok && time.Since(last) < 6*time.Hour {
		d.avMu.Unlock()
		return
	}
	d.avSeen[jid] = time.Now()
	d.avMu.Unlock()
	select {
	case d.avCh <- jid:
	default:
	}
}

func (d *Daemon) avatarWorker() {
	httpCli := &http.Client{Timeout: 8 * time.Second}
	for jidStr := range d.avCh {
		d.mu.RLock()
		cli := d.client
		db := d.db
		d.mu.RUnlock()
		if cli == nil || !cli.IsConnected() || db == nil {
			continue
		}
		var existing string
		_ = db.QueryRow(`SELECT avatar_path FROM chats WHERE jid = ?`, jidStr).Scan(&existing)
		if existing != "" {
			if st, err := os.Stat(existing); err == nil && time.Since(st.ModTime()) < 24*time.Hour {
				continue
			}
		}
		jid, err := types.ParseJID(jidStr)
		if err != nil {
			continue
		}
		ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
		info, err := cli.GetProfilePictureInfo(ctx, jid, &whatsmeow.GetProfilePictureParams{Preview: true})
		cancel()
		if err == nil && info != nil && info.URL != "" {
			resp, err := httpCli.Get(info.URL)
			if err == nil {
				data, rerr := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
				resp.Body.Close()
				if rerr == nil && len(data) > 64 {
					dst := filepath.Join(d.avatarDir, sanitizeID(jidStr)+".jpg")
					if os.WriteFile(dst, data, 0600) == nil {
						_, _ = db.Exec(`UPDATE chats SET avatar_path = ? WHERE jid = ?`, dst, jidStr)
						d.bump()
					}
				}
			}
		}
		time.Sleep(300 * time.Millisecond)
	}
}

func (d *Daemon) initialSync(cli *whatsmeow.Client, forceFull bool) {
	ctx := context.Background()
	marker := filepath.Join(d.dataDir, ".appstate_v2_done")
	full := forceFull
	if _, err := os.Stat(marker); err != nil {
		full = true
	}
	// 1. Sync WhatsApp AppState (Mute, Pin, Archive, Contacts, MarkChatAsRead) from main phone
	allOK := true
	for _, patch := range []appstate.WAPatchName{
		appstate.WAPatchCriticalUnblockLow,
		appstate.WAPatchRegularHigh,
		appstate.WAPatchRegularLow,
		appstate.WAPatchRegular,
	} {
		pctx, cancel := context.WithTimeout(ctx, 20*time.Second)
		if err := cli.FetchAppState(pctx, patch, full, false); err != nil {
			log.Printf("cheip-wa: FetchAppState(%s, full=%v): %v", patch, full, err)
			allOK = false
		}
		cancel()
	}
	if full && allOK {
		_ = os.WriteFile(marker, []byte("1"), 0600)
	}
	// 2. Sync joined group names
	d.syncGroupNames(cli)
	// 3. Reconcile any @lid duplicate rooms, import chat settings (mute/pin/archive), and refresh contact names
	d.reconcileChats(ctx, cli)
	d.syncChatSettings(ctx, cli)
	d.refreshAllNames(ctx, cli)
	d.bump()
	// 4. Queue avatars for top 25 most recent chats
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db != nil {
		rows, err := db.Query(`SELECT jid FROM chats WHERE archived = 0 ORDER BY pinned DESC, last_ts DESC LIMIT 25`)
		if err == nil {
			var jids []string
			for rows.Next() {
				var j string
				if rows.Scan(&j) == nil {
					jids = append(jids, j)
				}
			}
			rows.Close()
			for _, j := range jids {
				d.queueAvatar(j)
			}
		}
	}
}

func (d *Daemon) syncChatSettings(ctx context.Context, cli *whatsmeow.Client) {
	d.mu.RLock()
	sdb := d.sessDB
	db := d.db
	d.mu.RUnlock()
	if sdb == nil || db == nil {
		return
	}
	rows, err := sdb.Query(`SELECT chat_jid, muted_until, pinned, archived FROM whatsmeow_chat_settings`)
	if err != nil {
		return
	}
	type cs struct {
		jid        string
		mutedUntil int64
		pinned     bool
		archived   bool
	}
	var items []cs
	for rows.Next() {
		var x cs
		if rows.Scan(&x.jid, &x.mutedUntil, &x.pinned, &x.archived) == nil && x.jid != "" {
			items = append(items, x)
		}
	}
	rows.Close()

	for _, x := range items {
		raw, err := types.ParseJID(x.jid)
		if err != nil {
			continue
		}
		canon, _ := d.canonicalChatJID(ctx, cli, raw, types.EmptyJID)
		if canon.IsEmpty() {
			continue
		}
		pin := 0
		if x.pinned {
			pin = 1
		}
		arch := 0
		if x.archived {
			arch = 1
		}
		_, _ = db.Exec(`
			UPDATE chats SET muted_until = ?, pinned = ?, archived = ?
			WHERE jid = ?
		`, x.mutedUntil, pin, arch, canon.String())
	}
}

func (d *Daemon) reconcileChats(ctx context.Context, cli *whatsmeow.Client) {
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil || cli == nil || cli.Store == nil || cli.Store.LIDs == nil {
		return
	}
	rows, err := db.Query(`SELECT jid FROM chats WHERE jid LIKE '%@lid'`)
	if err != nil {
		return
	}
	var lids []string
	for rows.Next() {
		var j string
		if rows.Scan(&j) == nil {
			lids = append(lids, j)
		}
	}
	rows.Close()

	merged := 0
	for _, lidStr := range lids {
		lj, err := types.ParseJID(lidStr)
		if err != nil {
			continue
		}
		pn, err := cli.Store.LIDs.GetPNForLID(ctx, lj.ToNonAD())
		if err == nil && !pn.IsEmpty() {
			d.mergeChat(lidStr, pn.ToNonAD().String())
			merged++
		}
	}
	if merged > 0 {
		log.Printf("cheip-wa: merged %d duplicate @lid chats into canonical phone JIDs", merged)
	}
}

func (d *Daemon) refreshAllNames(ctx context.Context, cli *whatsmeow.Client) {
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil || cli == nil || cli.Store == nil || cli.Store.Contacts == nil {
		return
	}
	contacts, err := cli.Store.Contacts.GetAllContacts(ctx)
	if err != nil {
		return
	}
	// Build map from canonical JID -> best contact name (saved name wins over pushname)
	savedNames := map[string]string{}
	pushNames := map[string]string{}
	for jid, info := range contacts {
		canon, _ := d.canonicalChatJID(ctx, cli, jid, types.EmptyJID)
		if canon.IsEmpty() {
			continue
		}
		k := canon.String()
		if s := strings.TrimSpace(info.FullName); s != "" {
			savedNames[k] = s
		} else if s := strings.TrimSpace(info.FirstName); s != "" {
			if savedNames[k] == "" {
				savedNames[k] = s
			}
		} else if s := strings.TrimSpace(info.BusinessName); s != "" {
			if savedNames[k] == "" {
				savedNames[k] = s
			}
		}
		if s := strings.TrimSpace(info.PushName); s != "" && pushNames[k] == "" {
			pushNames[k] = s
		}
	}

	rows, err := db.Query(`SELECT jid, name, is_group FROM chats WHERE is_group = 0`)
	if err != nil {
		return
	}
	type pair struct{ jid, name string }
	var updates []pair
	for rows.Next() {
		var jid, cur string
		var grp int
		if rows.Scan(&jid, &cur, &grp) != nil {
			continue
		}
		if sn := savedNames[jid]; sn != "" && sn != cur {
			updates = append(updates, pair{jid, sn})
		} else if isNumericOrEmpty(cur) {
			if pn := pushNames[jid]; pn != "" {
				updates = append(updates, pair{jid, pn})
			}
		}
	}
	rows.Close()
	for _, u := range updates {
		_, _ = db.Exec(`UPDATE chats SET name = ? WHERE jid = ?`, u.name, u.jid)
	}
}

func (d *Daemon) onEvent(raw any) {
	ctx := context.Background()
	d.mu.RLock()
	cli := d.client
	db := d.db
	d.mu.RUnlock()

	switch v := raw.(type) {
	case *events.Connected:
		d.mu.Lock()
		d.state = "ready"
		d.lastErr = ""
		d.pairCode = ""
		cli = d.client
		if cli != nil && cli.Store != nil && cli.Store.ID != nil {
			d.selfID = cli.Store.ID.User
			d.selfName = cli.Store.PushName
		}
		d.mu.Unlock()
		d.bump()
		if cli != nil {
			_ = cli.SendPresence(ctx, types.PresenceAvailable)
			go d.initialSync(cli, false)
		}

	case *events.PairSuccess:
		d.mu.Lock()
		d.selfID = v.ID.User
		d.state = "connecting"
		d.pairCode = ""
		d.lastErr = ""
		d.mu.Unlock()
		d.bump()

	case *events.Disconnected:
		d.mu.Lock()
		if d.state == "ready" {
			d.state = "connecting"
		}
		d.mu.Unlock()
		d.bump()

	case *events.LoggedOut:
		d.setState("logged_out", "Sesi WhatsApp keluar. Silakan tautkan ulang.")

	case *events.Mute:
		if db == nil || v.Action == nil {
			return
		}
		canon, lid := d.canonicalChatJID(ctx, cli, v.JID, types.EmptyJID)
		if canon.IsEmpty() {
			return
		}
		var mutedUntil int64
		if v.Action.GetMuted() {
			end := v.Action.GetMuteEndTimestamp()
			if end <= 0 {
				mutedUntil = -1 // forever
			} else {
				if end > 1e12 {
					end = end / 1000
				}
				mutedUntil = end
			}
		}
		_, _ = db.Exec(`UPDATE chats SET muted_until = ? WHERE jid = ?`, mutedUntil, canon.String())
		if !lid.IsEmpty() {
			_, _ = db.Exec(`UPDATE chats SET muted_until = ? WHERE jid = ?`, mutedUntil, lid.String())
		}
		d.bump()

	case *events.Pin:
		if db == nil || v.Action == nil {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.JID, types.EmptyJID)
		if canon.IsEmpty() {
			return
		}
		pin := 0
		if v.Action.GetPinned() {
			pin = 1
		}
		_, _ = db.Exec(`UPDATE chats SET pinned = ? WHERE jid = ?`, pin, canon.String())
		d.bump()

	case *events.Archive:
		if db == nil || v.Action == nil {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.JID, types.EmptyJID)
		if canon.IsEmpty() {
			return
		}
		arch := 0
		if v.Action.GetArchived() {
			arch = 1
			_, _ = db.Exec(`UPDATE chats SET archived = 1, pinned = 0 WHERE jid = ?`, canon.String())
		} else {
			_, _ = db.Exec(`UPDATE chats SET archived = ? WHERE jid = ?`, arch, canon.String())
		}
		d.bump()

	case *events.MarkChatAsRead:
		if db == nil || v.Action == nil {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.JID, types.EmptyJID)
		if canon.IsEmpty() {
			return
		}
		if v.Action.GetRead() {
			_, _ = db.Exec(`UPDATE chats SET unread = 0 WHERE jid = ?`, canon.String())
		} else {
			_, _ = db.Exec(`UPDATE chats SET unread = MAX(unread, 1) WHERE jid = ?`, canon.String())
		}
		d.bump()

	case *events.Contact:
		if db == nil || v.Action == nil {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.JID, types.EmptyJID)
		if canon.IsEmpty() {
			return
		}
		nm := strings.TrimSpace(v.Action.GetFullName())
		if nm == "" {
			nm = strings.TrimSpace(v.Action.GetFirstName())
		}
		if nm != "" {
			_, _ = db.Exec(`UPDATE chats SET name = ? WHERE jid = ?`, nm, canon.String())
			d.bump()
		}

	case *events.PushName:
		if db == nil || strings.TrimSpace(v.NewPushName) == "" {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.JID, v.JIDAlt)
		if canon.IsEmpty() {
			return
		}
		var cur string
		if db.QueryRow(`SELECT name FROM chats WHERE jid = ?`, canon.String()).Scan(&cur) == nil && isNumericOrEmpty(cur) {
			_, _ = db.Exec(`UPDATE chats SET name = ? WHERE jid = ?`, strings.TrimSpace(v.NewPushName), canon.String())
			d.bump()
		}

	case *events.Receipt:
		if db == nil {
			return
		}
		canon, _ := d.canonicalChatJID(ctx, cli, v.Chat, v.SenderAlt)
		if v.Type == types.ReceiptTypeRead || v.Type == types.ReceiptTypeReadSelf || v.Type == types.ReceiptTypePlayed {
			if v.IsFromMe && !canon.IsEmpty() {
				_, _ = db.Exec(`UPDATE chats SET unread = 0 WHERE jid = ?`, canon.String())
			} else {
				for _, mid := range v.MessageIDs {
					_, _ = db.Exec(`UPDATE messages SET status = 3 WHERE id = ?`, mid)
				}
			}
			d.bump()
		} else if v.Type == types.ReceiptTypeDelivered {
			for _, mid := range v.MessageIDs {
				_, _ = db.Exec(`UPDATE messages SET status = MAX(status, 2) WHERE id = ?`, mid)
			}
			d.bump()
		}

	case *events.CallOffer:
		rawCaller := v.CallCreator
		if rawCaller.IsEmpty() {
			rawCaller = v.From
		}
		canon, _ := d.canonicalChatJID(ctx, cli, rawCaller, v.CallCreatorAlt)
		if canon.IsEmpty() {
			return
		}
		name := d.resolveName(ctx, canon, canon.User)
		isVideo := v.Data != nil && v.Data.GetChildByTag("video").Tag == "video"
		label := "Panggilan Suara Masuk"
		if isVideo {
			label = "Panggilan Video Masuk"
		}
		ts := v.Timestamp.Unix()
		if ts <= 0 {
			ts = time.Now().Unix()
		}
		cid := v.CallID
		if cid == "" {
			cid = fmt.Sprintf("%d", ts)
		}
		d.callMu.Lock()
		d.callInfo[cid] = [2]string{canon.String(), name}
		d.callMu.Unlock()

		d.saveMessage(canon.String(), "", name, false, "call-"+cid, name, canon.String(), "["+label+"]", ts, false, "", "", "", nil, "", "", "", 1, true)
		d.mu.Lock()
		d.latestNotif = &NotifInfo{
			ID:     "call-" + cid,
			ChatID: canon.String(),
			Title:  "Panggilan Masuk · " + name,
			Body:   label + " (jawab di HP utama)",
			Kind:   "call",
			TS:     ts,
		}
		d.mu.Unlock()
		d.bump()

	case *events.CallOfferNotice:
		target := v.GroupJID
		if target.IsEmpty() {
			target = v.From
		}
		canon, _ := d.canonicalChatJID(ctx, cli, target, v.CallCreatorAlt)
		if canon.IsEmpty() {
			return
		}
		isGroup := canon.Server == types.GroupServer
		chatName := d.resolveName(ctx, canon, canon.User)
		caller := chatName
		if isGroup && !v.CallCreator.IsEmpty() {
			cc, _ := d.canonicalChatJID(ctx, cli, v.CallCreator, v.CallCreatorAlt)
			caller = d.resolveName(ctx, cc, cc.User)
		}
		label := "Panggilan Suara Masuk"
		if v.Media == "video" {
			label = "Panggilan Video Masuk"
		}
		if isGroup {
			label = "Panggilan Grup (" + caller + ")"
		}
		ts := v.Timestamp.Unix()
		if ts <= 0 {
			ts = time.Now().Unix()
		}
		cid := v.CallID
		if cid == "" {
			cid = fmt.Sprintf("%d", ts)
		}
		d.callMu.Lock()
		d.callInfo[cid] = [2]string{canon.String(), chatName}
		d.callMu.Unlock()

		d.saveMessage(canon.String(), "", chatName, isGroup, "call-"+cid, caller, "", "["+label+"]", ts, false, "", "", "", nil, "", "", "", 1, true)
		d.mu.Lock()
		d.latestNotif = &NotifInfo{
			ID:     "call-" + cid,
			ChatID: canon.String(),
			Title:  "Panggilan Masuk · " + chatName,
			Body:   label + " (jawab di HP utama)",
			Kind:   "call",
			TS:     ts,
		}
		d.mu.Unlock()
		d.bump()

	case *events.CallTerminate:
		cid := v.CallID
		d.callMu.Lock()
		info, ok := d.callInfo[cid]
		delete(d.callInfo, cid)
		d.callMu.Unlock()
		if ok && (v.Reason == "timeout" || v.Reason == "offer" || v.Reason == "") {
			ts := time.Now().Unix()
			d.mu.Lock()
			d.latestNotif = &NotifInfo{
				ID:     "missed-" + cid,
				ChatID: info[0],
				Title:  "Panggilan Tak Terjawab",
				Body:   "Dari " + info[1],
				Kind:   "msg",
				TS:     ts,
			}
			d.mu.Unlock()
			d.bump()
		}

	case *events.ChatPresence:
		canon, _ := d.canonicalChatJID(ctx, cli, v.Chat, v.SenderAlt)
		if canon.IsEmpty() {
			return
		}
		d.typingMu.Lock()
		if v.State == types.ChatPresenceComposing {
			lbl := "sedang mengetik…"
			if v.Media == types.ChatPresenceMediaAudio {
				lbl = "merekam audio…"
			}
			if v.IsGroup {
				sn := d.resolveName(ctx, v.Sender, "")
				if sn != "" {
					lbl = sn + " " + lbl
				}
			}
			d.typing[canon.String()] = typingInfo{Label: lbl, Expires: time.Now().Add(8 * time.Second)}
		} else {
			delete(d.typing, canon.String())
		}
		d.typingMu.Unlock()
		d.bump()

	case *events.Message:
		if v.Info.Chat.String() == "status@broadcast" || v.Info.Chat.Server == types.NewsletterServer {
			return
		}
		// Resolve canonical chat JID using SenderAlt / RecipientAlt + LID store
		alt := v.Info.SenderAlt
		if v.Info.IsFromMe && !v.Info.RecipientAlt.IsEmpty() {
			alt = v.Info.RecipientAlt
		}
		canonChat, lidChat := d.canonicalChatJID(ctx, cli, v.Info.Chat, alt)
		if canonChat.IsEmpty() {
			return
		}

		// Handle reactions & revokes & message edits first
		unwrapped := unwrapMessage(v.Message)
		if unwrapped == nil {
			return
		}
		if rx := unwrapped.GetReactionMessage(); rx != nil {
			if k := rx.GetKey(); k != nil && k.GetID() != "" {
				senderCanon, _ := d.canonicalChatJID(ctx, cli, v.Info.Sender, v.Info.SenderAlt)
				d.applyReaction(k.GetID(), senderCanon.String(), rx.GetText())
			}
			return
		}
		if pm := unwrapped.GetProtocolMessage(); pm != nil {
			switch pm.GetType() {
			case waE2E.ProtocolMessage_REVOKE:
				if k := pm.GetKey(); k != nil && k.GetID() != "" {
					d.applyRevoke(k.GetID())
				}
				return
			case waE2E.ProtocolMessage_MESSAGE_EDIT:
				if k := pm.GetKey(); k != nil && k.GetID() != "" && pm.GetEditedMessage() != nil && db != nil {
					em := extractMsgContent(pm.GetEditedMessage())
					if em.text != "" {
						_, _ = db.Exec(`UPDATE messages SET text = ? WHERE id = ?`, em.text+" (diedit)", k.GetID())
						d.bump()
					}
				}
				return
			}
		}

		em := extractMsgContent(v.Message)
		if em.text == "" {
			return
		}
		isGroup := canonChat.Server == types.GroupServer
		chatName := d.resolveName(ctx, canonChat, "")
		if !isGroup && !v.Info.IsFromMe && v.Info.PushName != "" && isNumericOrEmpty(chatName) {
			chatName = v.Info.PushName
		}

		senderCanon, _ := d.canonicalChatJID(ctx, cli, v.Info.Sender, v.Info.SenderAlt)
		senderJIDStr := senderCanon.String()
		sender := ""
		if v.Info.IsFromMe {
			sender = "Anda"
		} else if isGroup {
			sender = d.resolveName(ctx, senderCanon, v.Info.PushName)
		} else {
			sender = chatName
		}

		quoteSender := ""
		if em.quoteID != "" {
			if em.quotePart != "" {
				if qj, err := types.ParseJID(em.quotePart); err == nil {
					qc, _ := d.canonicalChatJID(ctx, cli, qj, types.EmptyJID)
					if cli != nil && cli.Store != nil && cli.Store.ID != nil && qc.User == cli.Store.ID.User {
						quoteSender = "Anda"
					} else {
						quoteSender = d.resolveName(ctx, qc, "")
					}
				}
			}
			if quoteSender == "" {
				quoteSender = sender
			}
		}

		thumbPath := d.saveThumb(v.Info.ID, em.thumb)
		var mediaProto []byte
		if em.rawMediaMsg != nil {
			mediaProto, _ = proto.Marshal(em.rawMediaMsg)
		}

		ts := v.Info.Timestamp.Unix()
		if ts <= 0 {
			ts = time.Now().Unix()
		}
		lidStr := ""
		if !lidChat.IsEmpty() && lidChat.Server == types.HiddenUserServer {
			lidStr = lidChat.String()
		}
		d.saveMessage(
			canonChat.String(), lidStr, chatName, isGroup,
			v.Info.ID, sender, senderJIDStr, em.text, ts, v.Info.IsFromMe,
			em.mediaType, "", thumbPath, mediaProto,
			em.quoteID, quoteSender, em.quoteText,
			1, true,
		)

		// Clear typing indicator for this chat upon message arrival
		d.typingMu.Lock()
		delete(d.typing, canonChat.String())
		d.typingMu.Unlock()

		// Suppress notifications for muted or archived chats!
		if !v.Info.IsFromMe && time.Since(v.Info.Timestamp) < 5*time.Minute && !d.isChatSilent(canonChat.String()) {
			title := chatName
			body := em.text
			if isGroup && sender != "" {
				body = sender + ": " + em.text
			}
			d.mu.Lock()
			d.latestNotif = &NotifInfo{
				ID:     v.Info.ID,
				ChatID: canonChat.String(),
				Title:  title,
				Body:   body,
				TS:     ts,
			}
			d.mu.Unlock()
		}
		d.bump()
		d.queueAvatar(canonChat.String())

		if em.autoDownload && em.dl != nil {
			msgID := v.Info.ID
			go func() {
				_, _ = d.downloadMediaByID(msgID)
			}()
		}

	case *events.HistorySync:
		if v.Data == nil {
			return
		}
		// 1. Ingest all PhoneNumber <-> LID mappings FIRST!
		if cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
			var maps []store.LIDMapping
			for _, m := range v.Data.GetPhoneNumberToLidMappings() {
				pn, e1 := types.ParseJID(m.GetPnJID())
				lid, e2 := types.ParseJID(m.GetLidJID())
				if e1 == nil && e2 == nil && !pn.IsEmpty() && !lid.IsEmpty() {
					maps = append(maps, store.LIDMapping{LID: lid.ToNonAD(), PN: pn.ToNonAD()})
				}
			}
			if len(maps) > 0 {
				_ = cli.Store.LIDs.PutManyLIDMappings(ctx, maps)
			}
		}

		// 2. Ingest PushNames
		pushMap := map[string]string{}
		for _, pn := range v.Data.GetPushnames() {
			if pn.GetID() != "" && strings.TrimSpace(pn.GetPushname()) != "" {
				pushMap[pn.GetID()] = strings.TrimSpace(pn.GetPushname())
			}
		}

		// 3. Process conversations with canonical PN JID + Mute/Pin/Archive + Thumbnails + MediaProto
		for _, conv := range v.Data.GetConversations() {
			jidStr := conv.GetID()
			if jidStr == "" || jidStr == "status@broadcast" || strings.HasSuffix(jidStr, "@newsletter") {
				continue
			}
			pnStr := conv.GetPnJID()
			lidStr := conv.GetLidJID()
			var altJID types.JID
			if pnStr != "" {
				if pj, err := types.ParseJID(pnStr); err == nil {
					altJID = pj
				}
			}
			if lidStr != "" && pnStr != "" && cli != nil && cli.Store != nil && cli.Store.LIDs != nil {
				if lj, e1 := types.ParseJID(lidStr); e1 == nil {
					if pj, e2 := types.ParseJID(pnStr); e2 == nil {
						_ = cli.Store.LIDs.PutLIDMapping(ctx, lj.ToNonAD(), pj.ToNonAD())
					}
				}
			}
			rawJID, err := types.ParseJID(jidStr)
			if err != nil {
				continue
			}
			canonJID, lidJID := d.canonicalChatJID(ctx, cli, rawJID, altJID)
			if canonJID.IsEmpty() {
				continue
			}
			isGroup := canonJID.Server == types.GroupServer
			name := strings.TrimSpace(conv.GetName())
			if isNumericOrEmpty(name) {
				name = strings.TrimSpace(conv.GetDisplayName())
			}
			if isNumericOrEmpty(name) {
				name = d.resolveName(ctx, canonJID, pushMap[jidStr])
			}
			saveLid := ""
			if !lidJID.IsEmpty() && lidJID.Server == types.HiddenUserServer {
				saveLid = lidJID.String()
			} else if lidStr != "" {
				saveLid = lidStr
			}

			msgs := conv.GetMessages()
			start := 0
			if len(msgs) > 50 {
				start = len(msgs) - 50
			}
			for _, hm := range msgs[start:] {
				wm := hm.GetMessage()
				if wm == nil || wm.GetMessage() == nil {
					continue
				}
				unwrapped := unwrapMessage(wm.GetMessage())
				if unwrapped != nil {
					if rx := unwrapped.GetReactionMessage(); rx != nil {
						if k := rx.GetKey(); k != nil && k.GetID() != "" {
							d.applyReaction(k.GetID(), wm.GetParticipant(), rx.GetText())
						}
						continue
					}
				}
				em := extractMsgContent(wm.GetMessage())
				if em.text == "" {
					continue
				}
				key := wm.GetKey()
				isOut := key != nil && key.GetFromMe()
				msgID := ""
				if key != nil {
					msgID = key.GetID()
				}
				sender := ""
				senderJID := ""
				if isOut {
					sender = "Anda"
				} else if isGroup {
					if p := wm.GetParticipant(); p != "" {
						if pj, e := types.ParseJID(p); e == nil {
							sc, _ := d.canonicalChatJID(ctx, cli, pj, types.EmptyJID)
							senderJID = sc.String()
							sender = d.resolveName(ctx, sc, wm.GetPushName())
						}
					}
					if sender == "" {
						sender = wm.GetPushName()
					}
				} else {
					sender = name
					senderJID = canonJID.String()
				}
				quoteSender := ""
				if em.quoteID != "" && em.quotePart != "" {
					if qj, e := types.ParseJID(em.quotePart); e == nil {
						qc, _ := d.canonicalChatJID(ctx, cli, qj, types.EmptyJID)
						quoteSender = d.resolveName(ctx, qc, "")
					}
				}
				thumbPath := d.saveThumb(msgID, em.thumb)
				var mediaProto []byte
				if em.rawMediaMsg != nil {
					mediaProto, _ = proto.Marshal(em.rawMediaMsg)
				}
				ts := int64(wm.GetMessageTimestamp())
				if ts <= 0 {
					ts = int64(conv.GetConversationTimestamp())
				}
				st := 1
				if isOut {
					st = 2
				}
				d.saveMessage(
					canonJID.String(), saveLid, name, isGroup,
					msgID, sender, senderJID, em.text, ts, isOut,
					em.mediaType, "", thumbPath, mediaProto,
					em.quoteID, quoteSender, em.quoteText,
					st, false,
				)
			}

			// Apply Conversation metadata (Mute, Pin, Archive, Unread)
			if db != nil {
				var mutedUntil int64
				if me := conv.GetMuteEndTime(); me > 0 {
					if me > 1e12 {
						mutedUntil = int64(me / 1000)
					} else {
						mutedUntil = int64(me)
					}
				}
				pinned := 0
				if conv.GetPinned() > 0 {
					pinned = 1
				}
				archived := 0
				if conv.GetArchived() {
					archived = 1
				}
				_, _ = db.Exec(`
					UPDATE chats SET
						unread = ?,
						muted_until = CASE WHEN ? != 0 THEN ? ELSE muted_until END,
						pinned = CASE WHEN ? != 0 THEN 1 ELSE pinned END,
						archived = CASE WHEN ? != 0 THEN 1 ELSE archived END
					WHERE jid = ?
				`, conv.GetUnreadCount(), mutedUntil, mutedUntil, pinned, archived, canonJID.String())
			}
		}
		if cli != nil {
			d.reconcileChats(ctx, cli)
			d.refreshAllNames(ctx, cli)
		}
		d.bump()
	}
}

func (d *Daemon) syncGroupNames(cli *whatsmeow.Client) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	groups, err := cli.GetJoinedGroups(ctx)
	if err != nil {
		return
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		return
	}
	for _, g := range groups {
		if g == nil || strings.TrimSpace(g.Name) == "" {
			continue
		}
		jid := g.JID.ToNonAD().String()
		_, _ = db.Exec(`
			INSERT INTO chats(jid, name, last_text, last_ts, unread, is_group)
			VALUES (?, ?, '', 0, 0, 1)
			ON CONFLICT(jid) DO UPDATE SET name = excluded.name, is_group = 1
		`, jid, strings.TrimSpace(g.Name))
	}
}

func normalizePhone(raw string) string {
	var b strings.Builder
	for _, r := range raw {
		if r >= '0' && r <= '9' {
			b.WriteRune(r)
		}
	}
	s := b.String()
	if strings.HasPrefix(s, "0") && len(s) >= 9 {
		s = "62" + s[1:]
	}
	return s
}

func formatWhen(ts int64) string {
	if ts <= 0 {
		return ""
	}
	t := time.Unix(ts, 0).Local()
	now := time.Now().Local()
	if t.Year() == now.Year() && t.YearDay() == now.YearDay() {
		return t.Format("15:04")
	}
	if now.Sub(t) < 6*24*time.Hour {
		return t.Format("Mon 15:04")
	}
	return t.Format("02/01")
}

func sanitizeID(s string) string {
	var b strings.Builder
	for _, r := range s {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '-' || r == '_' {
			b.WriteRune(r)
		}
	}
	if b.Len() == 0 {
		return fmt.Sprintf("m%d", time.Now().UnixNano())
	}
	return b.String()
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(v)
}

func (d *Daemon) handleStatus(w http.ResponseWriter, r *http.Request) {
	d.mu.RLock()
	resp := StatusResp{
		State:       d.state,
		SelfName:    d.selfName,
		SelfID:      d.selfID,
		PairCode:    d.pairCode,
		QRPath:      d.qrPath,
		Error:       d.lastErr,
		Rev:         d.rev.Load(),
		LatestNotif: d.latestNotif,
	}
	db := d.db
	d.mu.RUnlock()
	if db != nil {
		now := time.Now().Unix()
		var tot, arch sql.NullInt64
		_ = db.QueryRow(`
			SELECT COALESCE(SUM(unread), 0) FROM chats
			WHERE archived = 0 AND NOT (muted_until < 0 OR muted_until > ?)
		`, now).Scan(&tot)
		_ = db.QueryRow(`SELECT COUNT(*) FROM chats WHERE archived = 1`).Scan(&arch)
		resp.UnreadTotal = int(tot.Int64)
		resp.ArchivedCount = int(arch.Int64)
	}
	writeJSON(w, 200, resp)
}

func (d *Daemon) handleChats(w http.ResponseWriter, r *http.Request) {
	q := strings.TrimSpace(r.URL.Query().Get("q"))
	tab := strings.TrimSpace(r.URL.Query().Get("tab"))
	if tab == "" {
		tab = "all"
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		writeJSON(w, 200, []ChatRow{})
		return
	}

	var where []string
	var args []any
	if q != "" {
		like := "%" + q + "%"
		where = append(where, `(name LIKE ? OR last_text LIKE ? OR jid LIKE ?)`)
		args = append(args, like, like, like)
	} else {
		switch tab {
		case "archived":
			where = append(where, `archived = 1`)
		case "unread":
			where = append(where, `archived = 0 AND unread > 0`)
		case "groups":
			where = append(where, `archived = 0 AND is_group = 1`)
		default:
			where = append(where, `archived = 0`)
		}
	}
	sqlStr := `SELECT jid, name, last_text, last_ts, unread, is_group, muted_until, pinned, archived, avatar_path FROM chats`
	if len(where) > 0 {
		sqlStr += " WHERE " + strings.Join(where, " AND ")
	}
	sqlStr += ` ORDER BY pinned DESC, last_ts DESC LIMIT 120`

	rows, err := db.Query(sqlStr, args...)
	if err != nil {
		writeJSON(w, 500, map[string]any{"error": err.Error()})
		return
	}
	defer rows.Close()

	now := time.Now()
	d.typingMu.RLock()
	typCopy := make(map[string]string, len(d.typing))
	for k, ti := range d.typing {
		if now.Before(ti.Expires) {
			typCopy[k] = ti.Label
		}
	}
	d.typingMu.RUnlock()

	out := make([]ChatRow, 0, 32)
	for rows.Next() {
		var c ChatRow
		var grp, pin, arch int
		var mutedUntil int64
		if err := rows.Scan(&c.ID, &c.Name, &c.Last, &c.TS, &c.Unread, &grp, &mutedUntil, &pin, &arch, &c.AvatarPath); err == nil {
			if c.Name == "" {
				c.Name = strings.Split(c.ID, "@")[0]
			}
			c.IsGroup = grp != 0
			c.Pinned = pin != 0
			c.Archived = arch != 0
			c.Muted = isMutedVal(mutedUntil)
			c.When = formatWhen(c.TS)
			c.Typing = typCopy[c.ID]
			if c.AvatarPath != "" {
				if _, err := os.Stat(c.AvatarPath); err != nil {
					c.AvatarPath = ""
				}
			}
			out = append(out, c)
		}
	}
	writeJSON(w, 200, out)
}

func (d *Daemon) handleMessages(w http.ResponseWriter, r *http.Request) {
	chat := strings.TrimSpace(r.URL.Query().Get("chat"))
	if chat == "" {
		writeJSON(w, 200, []MsgRow{})
		return
	}
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db == nil {
		writeJSON(w, 200, []MsgRow{})
		return
	}

	rows, err := db.Query(`
		SELECT id, sender, sender_jid, text, ts, is_out,
		       media_type, media_path, thumb_path, (media_proto IS NOT NULL AND length(media_proto) > 0),
		       quote_sender, quote_text, status, reactions, deleted
		FROM messages WHERE chat_jid = ?
		ORDER BY ts DESC LIMIT 70
	`, chat)
	if err != nil {
		writeJSON(w, 500, map[string]any{"error": err.Error()})
		return
	}
	defer rows.Close()

	list := make([]MsgRow, 0, 32)
	var autoDL []string
	for rows.Next() {
		var m MsgRow
		var isOut, canDL, del int
		if err := rows.Scan(
			&m.ID, &m.Sender, &m.SenderJID, &m.Text, &m.TS, &isOut,
			&m.MediaType, &m.MediaPath, &m.ThumbPath, &canDL,
			&m.QuoteSender, &m.QuoteText, &m.Status, &m.Reactions, &del,
		); err == nil {
			m.Out = isOut != 0
			m.CanDownload = canDL != 0
			m.Deleted = del != 0
			m.When = formatWhen(m.TS)
			if m.MediaPath != "" {
				if _, err := os.Stat(m.MediaPath); err != nil {
					m.MediaPath = ""
				}
			}
			if m.ThumbPath != "" {
				if _, err := os.Stat(m.ThumbPath); err != nil {
					m.ThumbPath = ""
				}
			}
			if m.MediaPath == "" && m.CanDownload && (m.MediaType == "image" || m.MediaType == "sticker") && len(autoDL) < 6 {
				autoDL = append(autoDL, m.ID)
			}
			list = append(list, m)
		}
	}
	sort.Slice(list, func(i, j int) bool { return list[i].TS < list[j].TS })

	// Lazily auto-download recent images/stickers in opened chat + avatar
	d.queueAvatar(chat)
	if len(autoDL) > 0 {
		go func(ids []string) {
			for _, id := range ids {
				_, _ = d.downloadMediaByID(id)
			}
		}(autoDL)
	}
	writeJSON(w, 200, list)
}

func (d *Daemon) handleChatRead(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat string `json:"chat"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || strings.TrimSpace(body.Chat) == "" {
		writeJSON(w, 400, map[string]any{"ok": false})
		return
	}
	chat := strings.TrimSpace(body.Chat)
	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if db == nil {
		writeJSON(w, 200, map[string]any{"ok": true})
		return
	}

	var curUnread int
	_ = db.QueryRow(`SELECT unread FROM chats WHERE jid = ?`, chat).Scan(&curUnread)
	_, _ = db.Exec(`UPDATE chats SET unread = 0 WHERE jid = ?`, chat)
	if curUnread > 0 {
		d.bump()
	}

	// Send real WhatsApp MarkRead receipt in background
	if cli != nil && cli.IsConnected() && curUnread > 0 {
		go func() {
			target, err := types.ParseJID(chat)
			if err != nil {
				return
			}
			rows, err := db.Query(`SELECT id, sender_jid FROM messages WHERE chat_jid = ? AND is_out = 0 ORDER BY ts DESC LIMIT 12`, chat)
			if err != nil {
				return
			}
			bySender := map[string][]types.MessageID{}
			for rows.Next() {
				var id, sj string
				if rows.Scan(&id, &sj) == nil && id != "" {
					bySender[sj] = append(bySender[sj], id)
				}
			}
			rows.Close()
			ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
			defer cancel()
			for sj, ids := range bySender {
				var senderJID types.JID
				if target.Server == types.GroupServer && sj != "" {
					senderJID, _ = types.ParseJID(sj)
				}
				_ = cli.MarkRead(ctx, ids, time.Now(), target, senderJID)
			}
		}()
	}
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleChatMute(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat  string `json:"chat"`
		Muted bool   `json:"muted"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || strings.TrimSpace(body.Chat) == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	chat := strings.TrimSpace(body.Chat)
	var mutedUntil int64
	if body.Muted {
		mutedUntil = -1 // forever
	}
	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if db != nil {
		_, _ = db.Exec(`UPDATE chats SET muted_until = ? WHERE jid = ?`, mutedUntil, chat)
		d.bump()
	}
	if cli != nil && cli.IsConnected() {
		if jid, err := types.ParseJID(chat); err == nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				_ = cli.SendAppState(ctx, appstate.BuildMute(jid, body.Muted, 0))
			}()
		}
	}
	writeJSON(w, 200, map[string]any{"ok": true, "muted": body.Muted})
}

func (d *Daemon) handleChatPin(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat   string `json:"chat"`
		Pinned bool   `json:"pinned"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || strings.TrimSpace(body.Chat) == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	chat := strings.TrimSpace(body.Chat)
	pin := 0
	if body.Pinned {
		pin = 1
	}
	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if db != nil {
		_, _ = db.Exec(`UPDATE chats SET pinned = ? WHERE jid = ?`, pin, chat)
		d.bump()
	}
	if cli != nil && cli.IsConnected() {
		if jid, err := types.ParseJID(chat); err == nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				_ = cli.SendAppState(ctx, appstate.BuildPin(jid, body.Pinned))
			}()
		}
	}
	writeJSON(w, 200, map[string]any{"ok": true, "pinned": body.Pinned})
}

func (d *Daemon) handleChatArchive(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat     string `json:"chat"`
		Archived bool   `json:"archived"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || strings.TrimSpace(body.Chat) == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	chat := strings.TrimSpace(body.Chat)
	arch := 0
	if body.Archived {
		arch = 1
	}
	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if db != nil {
		if body.Archived {
			_, _ = db.Exec(`UPDATE chats SET archived = 1, pinned = 0 WHERE jid = ?`, chat)
		} else {
			_, _ = db.Exec(`UPDATE chats SET archived = ? WHERE jid = ?`, arch, chat)
		}
		d.bump()
	}
	if cli != nil && cli.IsConnected() {
		if jid, err := types.ParseJID(chat); err == nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				_ = cli.SendAppState(ctx, appstate.BuildArchive(jid, body.Archived, time.Time{}, nil))
			}()
		}
	}
	writeJSON(w, 200, map[string]any{"ok": true, "archived": body.Archived})
}

func (d *Daemon) handleSend(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat           string `json:"chat"`
		Text           string `json:"text"`
		ReplyID        string `json:"reply_id"`
		ReplySender    string `json:"reply_sender"`
		ReplySenderJID string `json:"reply_sender_jid"`
		ReplyText      string `json:"reply_text"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	body.Text = strings.TrimSpace(body.Text)
	if body.Chat == "" || body.Text == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "chat dan pesan wajib diisi"})
		return
	}
	d.mu.RLock()
	cli := d.client
	d.mu.RUnlock()
	if cli == nil || !cli.IsConnected() {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "WhatsApp belum tersambung"})
		return
	}
	jid, err := types.ParseJID(body.Chat)
	if err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "JID tidak valid"})
		return
	}
	var msg *waE2E.Message
	if body.ReplyID != "" {
		part := body.ReplySenderJID
		if part == "" && jid.Server != types.GroupServer {
			part = jid.String()
		}
		ci := &waE2E.ContextInfo{
			StanzaID:      proto.String(body.ReplyID),
			QuotedMessage: &waE2E.Message{Conversation: proto.String(body.ReplyText)},
		}
		if part != "" {
			ci.Participant = proto.String(part)
		}
		msg = &waE2E.Message{
			ExtendedTextMessage: &waE2E.ExtendedTextMessage{
				Text:        proto.String(body.Text),
				ContextInfo: ci,
			},
		}
	} else {
		msg = &waE2E.Message{Conversation: proto.String(body.Text)}
	}

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	resp, err := cli.SendMessage(ctx, jid, msg)
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	isGroup := jid.Server == types.GroupServer
	chatName := d.resolveName(ctx, jid, "")
	ts := resp.Timestamp.Unix()
	if ts <= 0 {
		ts = time.Now().Unix()
	}
	d.saveMessage(
		jid.ToNonAD().String(), "", chatName, isGroup,
		resp.ID, "Anda", "", body.Text, ts, true,
		"", "", "", nil,
		body.ReplyID, body.ReplySender, body.ReplyText,
		1, false,
	)
	d.bump()
	writeJSON(w, 200, map[string]any{"ok": true, "id": resp.ID})
}

func (d *Daemon) handleSendMedia(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat    string `json:"chat"`
		Path    string `json:"path"`
		Caption string `json:"caption"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	body.Path = strings.TrimSpace(body.Path)
	if body.Chat == "" || body.Path == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "chat dan file wajib diisi"})
		return
	}
	d.mu.RLock()
	cli := d.client
	d.mu.RUnlock()
	if cli == nil || !cli.IsConnected() {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "WhatsApp belum tersambung"})
		return
	}
	jid, err := types.ParseJID(body.Chat)
	if err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "JID tidak valid"})
		return
	}
	data, err := os.ReadFile(body.Path)
	if err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Gagal baca file: " + err.Error()})
		return
	}
	if len(data) > 16*1024*1024 {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "File terlalu besar (maks 16 MB)"})
		return
	}

	ext := strings.ToLower(filepath.Ext(body.Path))
	mime := "application/octet-stream"
	isImage := false
	switch ext {
	case ".jpg", ".jpeg":
		mime = "image/jpeg"
		isImage = true
	case ".png":
		mime = "image/png"
		isImage = true
	case ".webp":
		mime = "image/webp"
		isImage = true
	case ".pdf":
		mime = "application/pdf"
	}

	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	var msg *waE2E.Message
	var mtype, txt string
	if isImage {
		up, err := cli.Upload(ctx, data, whatsmeow.MediaImage)
		if err != nil {
			writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal upload foto: " + err.Error()})
			return
		}
		var wpx, hpx uint32
		if cfg, _, err := image.DecodeConfig(bytes.NewReader(data)); err == nil {
			wpx, hpx = uint32(cfg.Width), uint32(cfg.Height)
		}
		imgMsg := &waE2E.ImageMessage{
			Caption:       proto.String(strings.TrimSpace(body.Caption)),
			Mimetype:      proto.String(mime),
			URL:           &up.URL,
			DirectPath:    &up.DirectPath,
			MediaKey:      up.MediaKey,
			FileEncSHA256: up.FileEncSHA256,
			FileSHA256:    up.FileSHA256,
			FileLength:    &up.FileLength,
			Width:         proto.Uint32(wpx),
			Height:        proto.Uint32(hpx),
		}
		msg = &waE2E.Message{ImageMessage: imgMsg}
		mtype = "image"
		txt = strings.TrimSpace(body.Caption)
		if txt == "" {
			txt = "[Foto]"
		}
	} else {
		up, err := cli.Upload(ctx, data, whatsmeow.MediaDocument)
		if err != nil {
			writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal upload file: " + err.Error()})
			return
		}
		fn := filepath.Base(body.Path)
		docMsg := &waE2E.DocumentMessage{
			Caption:       proto.String(strings.TrimSpace(body.Caption)),
			Mimetype:      proto.String(mime),
			FileName:      proto.String(fn),
			Title:         proto.String(fn),
			URL:           &up.URL,
			DirectPath:    &up.DirectPath,
			MediaKey:      up.MediaKey,
			FileEncSHA256: up.FileEncSHA256,
			FileSHA256:    up.FileSHA256,
			FileLength:    &up.FileLength,
		}
		msg = &waE2E.Message{DocumentMessage: docMsg}
		mtype = "file"
		txt = "[Dokumen] " + fn
	}

	resp, err := cli.SendMessage(ctx, jid, msg)
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal kirim media: " + err.Error()})
		return
	}
	dst := filepath.Join(d.mediaDir, sanitizeID(resp.ID)+ext)
	_ = os.WriteFile(dst, data, 0600)
	isGroup := jid.Server == types.GroupServer
	chatName := d.resolveName(ctx, jid, "")
	ts := resp.Timestamp.Unix()
	if ts <= 0 {
		ts = time.Now().Unix()
	}
	d.saveMessage(
		jid.ToNonAD().String(), "", chatName, isGroup,
		resp.ID, "Anda", "", txt, ts, true,
		mtype, dst, "", nil,
		"", "", "",
		1, false,
	)
	d.bump()
	writeJSON(w, 200, map[string]any{"ok": true, "id": resp.ID, "path": dst})
}

func (d *Daemon) handleMediaDownload(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID string `json:"id"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.ID == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "missing id"})
		return
	}
	path, err := d.downloadMediaByID(body.ID)
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	writeJSON(w, 200, map[string]any{"ok": true, "path": path})
}

func (d *Daemon) handleMediaSave(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Path string `json:"path"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Path == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "path kosong"})
		return
	}
	data, err := os.ReadFile(body.Path)
	if err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "File tidak ditemukan"})
		return
	}
	outDir := filepath.Join(homeDir(), "Pictures", "WhatsApp")
	_ = os.MkdirAll(outDir, 0755)
	ext := filepath.Ext(body.Path)
	if ext == "" {
		ext = ".jpg"
	}
	dst := filepath.Join(outDir, "WA-"+time.Now().Format("20060102-150405")+ext)
	if err := os.WriteFile(dst, data, 0644); err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	writeJSON(w, 200, map[string]any{"ok": true, "saved": dst})
}

func (d *Daemon) handleDeleteMsg(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat        string `json:"chat"`
		ID          string `json:"id"`
		ForEveryone bool   `json:"for_everyone"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.ID == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	d.mu.RLock()
	db := d.db
	cli := d.client
	d.mu.RUnlock()
	if body.ForEveryone && cli != nil && cli.IsConnected() && body.Chat != "" {
		if jid, err := types.ParseJID(body.Chat); err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			_, err := cli.SendMessage(ctx, jid, cli.BuildRevoke(jid, types.EmptyJID, body.ID))
			cancel()
			if err != nil {
				writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal tarik pesan: " + err.Error()})
				return
			}
			d.applyRevoke(body.ID)
			writeJSON(w, 200, map[string]any{"ok": true})
			return
		}
	}
	if db != nil {
		_, _ = db.Exec(`DELETE FROM messages WHERE id = ?`, body.ID)
		d.bump()
	}
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleNewChat(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Target string `json:"target"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	digits := normalizePhone(body.Target)
	if len(digits) < 8 {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Nomor HP tidak valid"})
		return
	}
	jid := types.NewJID(digits, types.DefaultUserServer)
	name := d.resolveName(context.Background(), jid, digits)
	d.mu.RLock()
	db := d.db
	d.mu.RUnlock()
	if db != nil {
		_, _ = db.Exec(`
			INSERT OR IGNORE INTO chats(jid, name, last_text, last_ts, unread, is_group)
			VALUES (?, ?, '', ?, 0, 0)
		`, jid.String(), name, time.Now().Unix())
		d.bump()
	}
	d.queueAvatar(jid.String())
	writeJSON(w, 200, map[string]any{"ok": true, "chat": jid.String(), "name": name})
}

func (d *Daemon) startQRFlow() error {
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	d.mu.Unlock()
	if cli == nil {
		return errors.New("client belum siap")
	}
	if cli.Store.ID != nil {
		if !cli.IsConnected() {
			return cli.Connect()
		}
		d.setState("ready", "")
		return nil
	}
	if cli.IsConnected() {
		cli.Disconnect()
	}
	ctx, cancel := context.WithCancel(context.Background())
	d.mu.Lock()
	d.qrCancel = cancel
	d.state = "connecting"
	d.lastErr = ""
	d.pairCode = ""
	d.mu.Unlock()
	d.bump()

	qrChan, err := cli.GetQRChannel(ctx)
	if err != nil {
		cancel()
		return err
	}
	if err := cli.Connect(); err != nil {
		cancel()
		return err
	}
	go func() {
		for evt := range qrChan {
			switch evt.Event {
			case "code":
				tmp := d.qrPath + ".tmp"
				if err := qrcode.WriteFile(evt.Code, qrcode.Medium, 256, tmp); err == nil {
					_ = os.Rename(tmp, d.qrPath)
					d.mu.Lock()
					d.state = "qr"
					d.lastErr = ""
					d.mu.Unlock()
					d.bump()
				}
			case "success":
				_ = os.Remove(filepath.Join(d.dataDir, ".appstate_v2_done"))
	_ = os.Remove(d.qrPath)
				return
			case "timeout", "err-client-outdated":
				d.setState("logged_out", "QR kedaluwarsa, ketuk Tampilkan QR lagi.")
				return
			}
		}
	}()
	return nil
}

func (d *Daemon) handleAuthQR(w http.ResponseWriter, r *http.Request) {
	if err := d.startQRFlow(); err != nil {
		d.setState("logged_out", err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleAuthPair(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Phone string `json:"phone"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	phone := normalizePhone(body.Phone)
	if len(phone) < 9 {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Masukkan nomor WhatsApp (contoh: 0812... atau 62812...)"})
		return
	}
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	d.mu.Unlock()
	if cli == nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": "client belum siap"})
		return
	}
	if cli.Store.ID != nil {
		writeJSON(w, 200, map[string]any{"ok": true, "code": ""})
		return
	}
	if cli.IsConnected() {
		cli.Disconnect()
	}
	ctx, cancel := context.WithCancel(context.Background())
	d.mu.Lock()
	d.qrCancel = cancel
	d.state = "connecting"
	d.lastErr = ""
	d.pairCode = ""
	d.mu.Unlock()
	d.bump()

	qrChan, err := cli.GetQRChannel(ctx)
	if err != nil {
		cancel()
		d.setState("logged_out", err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	if err := cli.Connect(); err != nil {
		cancel()
		d.setState("logged_out", err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	select {
	case _, ok := <-qrChan:
		if !ok {
			cancel()
			d.setState("logged_out", "Koneksi ditutup WhatsApp")
			writeJSON(w, 500, map[string]any{"ok": false, "error": "Koneksi ditutup WhatsApp"})
			return
		}
	case <-time.After(12 * time.Second):
		cancel()
		d.setState("logged_out", "Timeout menyambung server WhatsApp")
		writeJSON(w, 504, map[string]any{"ok": false, "error": "Timeout menyambung server WhatsApp"})
		return
	}
	go func() {
		for range qrChan {
		}
	}()

	pctx, pcancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer pcancel()
	code, err := cli.PairPhone(pctx, phone, true, whatsmeow.PairClientChrome, "Chrome (Linux)")
	if err != nil {
		d.setState("logged_out", "Gagal minta kode: "+err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	if len(code) == 8 {
		code = code[:4] + "-" + code[4:]
	}
	d.mu.Lock()
	d.state = "pairing"
	d.pairCode = code
	d.lastErr = ""
	d.mu.Unlock()
	d.bump()
	writeJSON(w, 200, map[string]any{"ok": true, "code": code})
}

func (d *Daemon) handleLogout(w http.ResponseWriter, r *http.Request) {
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	sdb := d.sessDB
	cdb := d.db
	d.client = nil
	d.sessDB = nil
	d.db = nil
	d.latestNotif = nil
	d.mu.Unlock()

	if cli != nil {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = cli.Logout(ctx)
		cancel()
		cli.Disconnect()
	}
	if sdb != nil {
		_ = sdb.Close()
	}
	if cdb != nil {
		_ = cdb.Close()
	}
	_ = os.Remove(filepath.Join(d.dataDir, "session.db"))
	_ = os.Remove(filepath.Join(d.dataDir, "session.db-wal"))
	_ = os.Remove(filepath.Join(d.dataDir, "session.db-shm"))
	_ = os.Remove(filepath.Join(d.dataDir, "chats.db"))
	_ = os.Remove(filepath.Join(d.dataDir, "chats.db-wal"))
	_ = os.Remove(filepath.Join(d.dataDir, "chats.db-shm"))
	_ = os.Remove(filepath.Join(d.dataDir, ".appstate_v2_done"))
	_ = os.Remove(d.qrPath)

	db, err := initChatsDB(filepath.Join(d.dataDir, "chats.db"))
	if err == nil {
		d.mu.Lock()
		d.db = db
		d.mu.Unlock()
	}
	_ = d.initClient()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleRefresh(w http.ResponseWriter, r *http.Request) {
	d.mu.RLock()
	cli := d.client
	d.mu.RUnlock()
	if cli != nil {
		if cli.Store.ID != nil && !cli.IsConnected() {
			go func() { _ = cli.Connect() }()
		} else if cli.IsConnected() {
			full := r.URL.Query().Get("full") == "1"
			go d.initialSync(cli, full)
		}
	}
	d.bump()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func main() {
	home := homeDir()
	dataDir := envOr("CHEIP_WA_DATA", filepath.Join(home, ".local", "share", "cheip", "wa"))
	cacheDir := envOr("CHEIP_WA_CACHE", filepath.Join(home, ".cache", "cheip", "wa"))
	mediaDir := filepath.Join(cacheDir, "media")
	avatarDir := filepath.Join(cacheDir, "avatars")
	_ = os.MkdirAll(dataDir, 0700)
	_ = os.MkdirAll(mediaDir, 0700)
	_ = os.MkdirAll(avatarDir, 0700)

	db, err := initChatsDB(filepath.Join(dataDir, "chats.db"))
	if err != nil {
		log.Fatalf("init chats.db: %v", err)
	}
	d := &Daemon{
		dataDir:    dataDir,
		cacheDir:   cacheDir,
		mediaDir:   mediaDir,
		avatarDir:  avatarDir,
		qrPath:     filepath.Join(cacheDir, "qr.png"),
		db:         db,
		state:      "logged_out",
		typing:     map[string]typingInfo{},
		dlInFlight: map[string]bool{},
		avCh:       make(chan string, 128),
		avSeen:     map[string]time.Time{},
		callInfo:   map[string][2]string{},
	}
	d.rev.Store(1)
	go d.avatarWorker()
	if err := d.initClient(); err != nil {
		log.Printf("initClient error: %v", err)
		d.setState("logged_out", err.Error())
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/status", d.handleStatus)
	mux.HandleFunc("/chats", d.handleChats)
	mux.HandleFunc("/messages", d.handleMessages)
	mux.HandleFunc("/send", d.handleSend)
	mux.HandleFunc("/send_media", d.handleSendMedia)
	mux.HandleFunc("/newchat", d.handleNewChat)
	mux.HandleFunc("/chat/read", d.handleChatRead)
	mux.HandleFunc("/chat/mute", d.handleChatMute)
	mux.HandleFunc("/chat/pin", d.handleChatPin)
	mux.HandleFunc("/chat/archive", d.handleChatArchive)
	mux.HandleFunc("/media/download", d.handleMediaDownload)
	mux.HandleFunc("/media/save", d.handleMediaSave)
	mux.HandleFunc("/message/delete", d.handleDeleteMsg)
	mux.HandleFunc("/auth/qr", d.handleAuthQR)
	mux.HandleFunc("/auth/pair", d.handleAuthPair)
	mux.HandleFunc("/auth/logout", d.handleLogout)
	mux.HandleFunc("/refresh", d.handleRefresh)

	log.Printf("cheip-wa v2 listening on %s", listenAddr)
	if err := http.ListenAndServe(listenAddr, mux); err != nil {
		log.Fatalf("http: %v", err)
	}
}
