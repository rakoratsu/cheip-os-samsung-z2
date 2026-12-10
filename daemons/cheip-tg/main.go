package main

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"image"
	"image/color"
	"image/png"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gotd/td/session"
	"github.com/gotd/td/telegram"
	"github.com/gotd/td/telegram/auth"
	"github.com/gotd/td/telegram/auth/qrlogin"
	"github.com/gotd/td/tg"
	"github.com/gotd/td/tgerr"
	"rsc.io/qr"
)

type Config struct {
	APIID   int    `json:"api_id"`
	APIHash string `json:"api_hash"`
}

type NotifInfo struct {
	ID     string `json:"id"`
	ChatID string `json:"chat_id"`
	Title  string `json:"title"`
	Body   string `json:"body"`
	TS     int64  `json:"ts"`
}

type StatusResp struct {
	State       string     `json:"state"`
	SelfName    string     `json:"self_name"`
	SelfID      string     `json:"self_id"`
	PairCode    string     `json:"pair_code"`
	QRPath      string     `json:"qr_path"`
	Error       string     `json:"error"`
	UnreadTotal int        `json:"unread_total"`
	Rev         uint64     `json:"rev"`
	LatestNotif *NotifInfo `json:"latest_notif,omitempty"`
}

type ChatRow struct {
	ID      string `json:"id"`
	Name    string `json:"name"`
	Last    string `json:"last"`
	When    string `json:"when"`
	TS      int64  `json:"ts"`
	Unread  int    `json:"unread"`
	IsGroup bool   `json:"is_group"`
}

type MsgRow struct {
	ID        string `json:"id"`
	Sender    string `json:"sender"`
	Text      string `json:"text"`
	When      string `json:"when"`
	TS        int64  `json:"ts"`
	Out       bool   `json:"out"`
	MediaType string `json:"media_type"`
	MediaPath string `json:"media_path"`
}

type PeerInfo struct {
	ID         string `json:"id"`
	Kind       string `json:"kind"` // "user" | "chat" | "channel"
	RawID      int64  `json:"raw_id"`
	AccessHash int64  `json:"access_hash"`
	Name       string `json:"name"`
	IsGroup    bool   `json:"is_group"`
}

type DiskCache struct {
	Peers map[string]*PeerInfo `json:"peers"`
	Chats map[string]*ChatRow  `json:"chats"`
	Msgs  map[string][]MsgRow  `json:"msgs"`
}

type Daemon struct {
	dataDir    string
	cacheDir   string
	configPath string
	sessPath   string
	cachePath  string
	qrPath     string

	mu           sync.RWMutex
	cfg          Config
	client       *telegram.Client
	runCtx       context.Context
	runCancel    context.CancelFunc
	qrCancel     context.CancelFunc
	onLoginToken qrlogin.LoggedIn
	clientReady  bool

	state         string
	lastErr       string
	selfName      string
	selfID        string
	pendingPhone  string
	phoneCodeHash string
	latestNotif   *NotifInfo
	rev           atomic.Uint64

	peers map[string]*PeerInfo
	chats map[string]*ChatRow
	msgs  map[string][]MsgRow
}

func (d *Daemon) bump() {
	d.rev.Add(1)
}

func (d *Daemon) setState(st, errMsg string) {
	d.mu.Lock()
	d.state = st
	d.lastErr = errMsg
	d.mu.Unlock()
	d.bump()
}

func (d *Daemon) saveCache() {
	d.mu.RLock()
	dc := DiskCache{
		Peers: d.peers,
		Chats: d.chats,
		Msgs:  d.msgs,
	}
	b, err := json.Marshal(dc)
	d.mu.RUnlock()
	if err == nil {
		tmp := d.cachePath + ".tmp"
		if os.WriteFile(tmp, b, 0600) == nil {
			_ = os.Rename(tmp, d.cachePath)
		}
	}
}

func (d *Daemon) loadCache() {
	b, err := os.ReadFile(d.cachePath)
	if err != nil {
		return
	}
	var dc DiskCache
	if json.Unmarshal(b, &dc) == nil {
		d.mu.Lock()
		if dc.Peers != nil {
			d.peers = dc.Peers
		}
		if dc.Chats != nil {
			d.chats = dc.Chats
		}
		if dc.Msgs != nil {
			d.msgs = dc.Msgs
		}
		d.mu.Unlock()
	}
}

func (d *Daemon) loadConfig() bool {
	b, err := os.ReadFile(d.configPath)
	if err != nil {
		return false
	}
	var c Config
	if json.Unmarshal(b, &c) == nil && c.APIID > 0 && strings.TrimSpace(c.APIHash) != "" {
		d.mu.Lock()
		d.cfg = c
		d.mu.Unlock()
		return true
	}
	return false
}

func (d *Daemon) saveConfig(c Config) error {
	b, err := json.MarshalIndent(c, "", "  ")
	if err != nil {
		return err
	}
	return os.WriteFile(d.configPath, b, 0600)
}

func peerKey(p tg.PeerClass) string {
	switch v := p.(type) {
	case *tg.PeerUser:
		return fmt.Sprintf("u:%d", v.UserID)
	case *tg.PeerChat:
		return fmt.Sprintf("c:%d", v.ChatID)
	case *tg.PeerChannel:
		return fmt.Sprintf("ch:%d", v.ChannelID)
	}
	return ""
}

func (d *Daemon) inputPeer(chatID string) tg.InputPeerClass {
	d.mu.RLock()
	pi := d.peers[chatID]
	d.mu.RUnlock()
	if pi == nil {
		return nil
	}
	switch pi.Kind {
	case "user":
		return &tg.InputPeerUser{UserID: pi.RawID, AccessHash: pi.AccessHash}
	case "chat":
		return &tg.InputPeerChat{ChatID: pi.RawID}
	case "channel":
		return &tg.InputPeerChannel{ChannelID: pi.RawID, AccessHash: pi.AccessHash}
	}
	return nil
}

func userDisplayName(u *tg.User) string {
	if u == nil {
		return ""
	}
	name := strings.TrimSpace(u.FirstName + " " + u.LastName)
	if name == "" && u.Username != "" {
		name = "@" + u.Username
	}
	if name == "" {
		name = strconv.FormatInt(u.ID, 10)
	}
	return name
}

func (d *Daemon) indexEntitiesLocked(users []tg.UserClass, chats []tg.ChatClass) {
	for _, uc := range users {
		u, ok := uc.(*tg.User)
		if !ok || u == nil {
			continue
		}
		k := fmt.Sprintf("u:%d", u.ID)
		name := userDisplayName(u)
		if u.Self {
			name = "Saved Messages"
		}
		d.peers[k] = &PeerInfo{
			ID:         k,
			Kind:       "user",
			RawID:      u.ID,
			AccessHash: u.AccessHash,
			Name:       name,
			IsGroup:    false,
		}
	}
	for _, cc := range chats {
		switch c := cc.(type) {
		case *tg.Chat:
			k := fmt.Sprintf("c:%d", c.ID)
			d.peers[k] = &PeerInfo{
				ID:      k,
				Kind:    "chat",
				RawID:   c.ID,
				Name:    c.Title,
				IsGroup: true,
			}
		case *tg.Channel:
			k := fmt.Sprintf("ch:%d", c.ID)
			d.peers[k] = &PeerInfo{
				ID:         k,
				Kind:       "channel",
				RawID:      c.ID,
				AccessHash: c.AccessHash,
				Name:       c.Title,
				IsGroup:    true,
			}
		}
	}
}

func tgMsgText(m *tg.Message) (string, string) {
	if m == nil {
		return "", ""
	}
	txt := strings.TrimSpace(m.Message)
	mtype := ""
	if m.Media != nil {
		switch m.Media.(type) {
		case *tg.MessageMediaPhoto:
			mtype = "image"
			if txt == "" {
				txt = "[Foto]"
			} else {
				txt = "[Foto] " + txt
			}
		case *tg.MessageMediaDocument:
			mtype = "file"
			if txt == "" {
				txt = "[Media/File]"
			}
		case *tg.MessageMediaGeo, *tg.MessageMediaGeoLive:
			if txt == "" {
				txt = "[Lokasi]"
			}
		case *tg.MessageMediaContact:
			if txt == "" {
				txt = "[Kontak]"
			}
		case *tg.MessageMediaPoll:
			if txt == "" {
				txt = "[Polling]"
			}
		}
	}
	return txt, mtype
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
	if t.Year() == now.Year() && now.YearDay()-t.YearDay() == 1 {
		return "Kemarin"
	}
	return t.Format("02/01")
}

func (d *Daemon) appendMessageLocked(chatID string, row MsgRow, incUnread bool) {
	list := d.msgs[chatID]
	for _, ex := range list {
		if ex.ID == row.ID {
			return
		}
	}
	list = append(list, row)
	sort.Slice(list, func(i, j int) bool { return list[i].TS < list[j].TS })
	if len(list) > 80 {
		list = list[len(list)-80:]
	}
	d.msgs[chatID] = list

	ch := d.chats[chatID]
	if ch == nil {
		name := chatID
		isGroup := false
		if pi := d.peers[chatID]; pi != nil {
			name = pi.Name
			isGroup = pi.IsGroup
		}
		ch = &ChatRow{ID: chatID, Name: name, IsGroup: isGroup}
		d.chats[chatID] = ch
	}
	if row.TS >= ch.TS {
		ch.Last = row.Text
		ch.TS = row.TS
		ch.When = formatWhen(row.TS)
	}
	if incUnread && !row.Out {
		ch.Unread++
	}
}

func (d *Daemon) handleIncomingTGMessage(e tg.Entities, msgClass tg.MessageClass) {
	m, ok := msgClass.(*tg.Message)
	if !ok || m == nil {
		return
	}
	txt, mtype := tgMsgText(m)
	if txt == "" {
		return
	}
	cid := peerKey(m.PeerID)
	if cid == "" {
		return
	}

	d.mu.Lock()
	for _, u := range e.Users {
		k := fmt.Sprintf("u:%d", u.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "user", RawID: u.ID, AccessHash: u.AccessHash, Name: userDisplayName(u)}
	}
	for _, c := range e.Chats {
		k := fmt.Sprintf("c:%d", c.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "chat", RawID: c.ID, Name: c.Title, IsGroup: true}
	}
	for _, c := range e.Channels {
		k := fmt.Sprintf("ch:%d", c.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "channel", RawID: c.ID, AccessHash: c.AccessHash, Name: c.Title, IsGroup: true}
	}
	sender := ""
	if m.Out {
		sender = "Anda"
	} else if m.FromID != nil {
		if pi := d.peers[peerKey(m.FromID)]; pi != nil {
			sender = pi.Name
		}
	}
	if sender == "" {
		if pi := d.peers[cid]; pi != nil {
			sender = pi.Name
		}
	}
	ts := int64(m.Date)
	if ts <= 0 {
		ts = time.Now().Unix()
	}
	row := MsgRow{
		ID:        strconv.Itoa(m.ID),
		Sender:    sender,
		Text:      txt,
		When:      time.Unix(ts, 0).Local().Format("15:04"),
		TS:        ts,
		Out:       m.Out,
		MediaType: mtype,
	}
	d.appendMessageLocked(cid, row, true)
	if !m.Out {
		title := sender
		if pi := d.peers[cid]; pi != nil && pi.Name != "" {
			title = pi.Name
		}
		d.latestNotif = &NotifInfo{
			ID:     row.ID,
			ChatID: cid,
			Title:  title,
			Body:   txt,
			TS:     ts,
		}
	}
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
}

func (d *Daemon) syncDialogs(ctx context.Context) error {
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli == nil || !ready {
		return errors.New("client belum terhubung")
	}

	cctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	res, err := cli.API().MessagesGetDialogs(cctx, &tg.MessagesGetDialogsRequest{
		OffsetPeer: &tg.InputPeerEmpty{},
		Limit:      60,
	})
	if err != nil {
		return err
	}

	var dialogs []tg.DialogClass
	var messages []tg.MessageClass
	var chats []tg.ChatClass
	var users []tg.UserClass

	switch v := res.(type) {
	case *tg.MessagesDialogs:
		dialogs, messages, chats, users = v.Dialogs, v.Messages, v.Chats, v.Users
	case *tg.MessagesDialogsSlice:
		dialogs, messages, chats, users = v.Dialogs, v.Messages, v.Chats, v.Users
	default:
		return nil
	}

	msgByID := make(map[int]*tg.Message, len(messages))
	for _, mc := range messages {
		if m, ok := mc.(*tg.Message); ok {
			msgByID[m.ID] = m
		}
	}

	d.mu.Lock()
	d.indexEntitiesLocked(users, chats)
	for _, dc := range dialogs {
		dl, ok := dc.(*tg.Dialog)
		if !ok {
			continue
		}
		cid := peerKey(dl.Peer)
		if cid == "" {
			continue
		}
		pi := d.peers[cid]
		name := cid
		isGroup := false
		if pi != nil {
			name = pi.Name
			isGroup = pi.IsGroup
		}
		lastText := ""
		var lastTS int64
		if m := msgByID[dl.TopMessage]; m != nil {
			lastText, _ = tgMsgText(m)
			lastTS = int64(m.Date)
		}
		d.chats[cid] = &ChatRow{
			ID:      cid,
			Name:    name,
			Last:    lastText,
			When:    formatWhen(lastTS),
			TS:      lastTS,
			Unread:  dl.UnreadCount,
			IsGroup: isGroup,
		}
	}
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
	return nil
}

func (d *Daemon) startClient() {
	d.mu.Lock()
	if d.runCancel != nil {
		d.runCancel()
		d.runCancel = nil
	}
	cfg := d.cfg
	if cfg.APIID <= 0 || cfg.APIHash == "" {
		d.state = "need_config"
		d.clientReady = false
		d.mu.Unlock()
		d.bump()
		return
	}
	ctx, cancel := context.WithCancel(context.Background())
	d.runCtx = ctx
	d.runCancel = cancel
	d.state = "connecting"
	d.lastErr = ""
	d.clientReady = false
	d.mu.Unlock()
	d.bump()

	dispatcher := tg.NewUpdateDispatcher()
	onLoginToken := qrlogin.OnLoginToken(dispatcher)
	dispatcher.OnNewMessage(func(ctx context.Context, e tg.Entities, u *tg.UpdateNewMessage) error {
		d.handleIncomingTGMessage(e, u.Message)
		return nil
	})
	dispatcher.OnNewChannelMessage(func(ctx context.Context, e tg.Entities, u *tg.UpdateNewChannelMessage) error {
		d.handleIncomingTGMessage(e, u.Message)
		return nil
	})

	cli := telegram.NewClient(cfg.APIID, cfg.APIHash, telegram.Options{
		SessionStorage: &session.FileStorage{Path: d.sessPath},
		UpdateHandler:  dispatcher,
		Device: telegram.DeviceConfig{
			DeviceModel:   "Samsung Z2 (Cheip OS)",
			SystemVersion: "Linux 7.3",
			AppVersion:    "1.0.0",
			LangCode:      "id",
		},
	})

	d.mu.Lock()
	d.client = cli
	d.onLoginToken = onLoginToken
	d.mu.Unlock()

	go func() {
		for {
			if ctx.Err() != nil {
				return
			}
			err := cli.Run(ctx, func(rctx context.Context) error {
				d.mu.Lock()
				d.clientReady = true
				d.mu.Unlock()

				st, err := cli.Auth().Status(rctx)
				if err != nil {
					d.setState("logged_out", "Gagal cek status Telegram: "+err.Error())
				} else if st.Authorized {
					d.mu.Lock()
					d.state = "ready"
					d.lastErr = ""
					if st.User != nil {
						d.selfName = userDisplayName(st.User)
						d.selfID = strconv.FormatInt(st.User.ID, 10)
					}
					d.mu.Unlock()
					d.bump()
					go func() { _ = d.syncDialogs(rctx) }()
				} else {
					d.setState("logged_out", "")
				}
				<-rctx.Done()
				return rctx.Err()
			})
			d.mu.Lock()
			d.clientReady = false
			d.mu.Unlock()
			if ctx.Err() != nil {
				return
			}
			if err != nil {
				d.setState("connecting", "Menyambung ulang Telegram…")
			}
			time.Sleep(4 * time.Second)
		}
	}()
}

func randInt64() int64 {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return int64(binary.LittleEndian.Uint64(b[:]))
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(v)
}

func (d *Daemon) handleStatus(w http.ResponseWriter, r *http.Request) {
	d.mu.RLock()
	st := d.state
	selfName := d.selfName
	selfID := d.selfID
	errMsg := d.lastErr
	notif := d.latestNotif
	unread := 0
	for _, c := range d.chats {
		unread += c.Unread
	}
	d.mu.RUnlock()

	writeJSON(w, 200, StatusResp{
		State:       st,
		SelfName:    selfName,
		SelfID:      selfID,
		QRPath:      d.qrPath,
		Error:       errMsg,
		UnreadTotal: unread,
		Rev:         d.rev.Load(),
		LatestNotif: notif,
	})
}

func (d *Daemon) handleChats(w http.ResponseWriter, r *http.Request) {
	q := strings.TrimSpace(strings.ToLower(r.URL.Query().Get("q")))
	d.mu.RLock()
	out := make([]ChatRow, 0, len(d.chats))
	for _, c := range d.chats {
		if q != "" && !strings.Contains(strings.ToLower(c.Name), q) && !strings.Contains(strings.ToLower(c.Last), q) {
			continue
		}
		cp := *c
		cp.When = formatWhen(cp.TS)
		out = append(out, cp)
	}
	d.mu.RUnlock()
	sort.Slice(out, func(i, j int) bool { return out[i].TS > out[j].TS })
	if len(out) > 80 {
		out = out[:80]
	}
	writeJSON(w, 200, out)
}

func (d *Daemon) handleMessages(w http.ResponseWriter, r *http.Request) {
	chatID := strings.TrimSpace(r.URL.Query().Get("chat"))
	if chatID == "" {
		writeJSON(w, 200, []MsgRow{})
		return
	}
	limit := 50
	if l, err := strconv.Atoi(r.URL.Query().Get("limit")); err == nil && l > 0 && l <= 100 {
		limit = l
	}

	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	st := d.state
	d.mu.RUnlock()

	if cli != nil && ready && st == "ready" {
		if peer := d.inputPeer(chatID); peer != nil {
			ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
			res, err := cli.API().MessagesGetHistory(ctx, &tg.MessagesGetHistoryRequest{
				Peer:  peer,
				Limit: limit,
			})
			cancel()
			if err == nil {
				var messages []tg.MessageClass
				var users []tg.UserClass
				var chats []tg.ChatClass
				switch v := res.(type) {
				case *tg.MessagesMessages:
					messages, users, chats = v.Messages, v.Users, v.Chats
				case *tg.MessagesMessagesSlice:
					messages, users, chats = v.Messages, v.Users, v.Chats
				case *tg.MessagesChannelMessages:
					messages, users, chats = v.Messages, v.Users, v.Chats
				}
				d.mu.Lock()
				d.indexEntitiesLocked(users, chats)
				rows := make([]MsgRow, 0, len(messages))
				var maxID int
				for _, mc := range messages {
					m, ok := mc.(*tg.Message)
					if !ok || m == nil {
						continue
					}
					if m.ID > maxID {
						maxID = m.ID
					}
					txt, mtype := tgMsgText(m)
					if txt == "" {
						continue
					}
					sender := ""
					if m.Out {
						sender = "Anda"
					} else if m.FromID != nil {
						if pi := d.peers[peerKey(m.FromID)]; pi != nil {
							sender = pi.Name
						}
					}
					if sender == "" {
						if pi := d.peers[chatID]; pi != nil {
							sender = pi.Name
						}
					}
					ts := int64(m.Date)
					rows = append(rows, MsgRow{
						ID:        strconv.Itoa(m.ID),
						Sender:    sender,
						Text:      txt,
						When:      time.Unix(ts, 0).Local().Format("15:04"),
						TS:        ts,
						Out:       m.Out,
						MediaType: mtype,
					})
				}
				sort.Slice(rows, func(i, j int) bool { return rows[i].TS < rows[j].TS })
				d.msgs[chatID] = rows
				if ch := d.chats[chatID]; ch != nil && ch.Unread > 0 {
					ch.Unread = 0
					d.bump()
				}
				d.mu.Unlock()
				go d.saveCache()

				// Best-effort read receipt
				if maxID > 0 {
					go func() {
						rctx, rcancel := context.WithTimeout(context.Background(), 5*time.Second)
						defer rcancel()
						if chPeer, ok := peer.(*tg.InputPeerChannel); ok {
							_, _ = cli.API().ChannelsReadHistory(rctx, &tg.ChannelsReadHistoryRequest{
								Channel: &tg.InputChannel{ChannelID: chPeer.ChannelID, AccessHash: chPeer.AccessHash},
								MaxID:   maxID,
							})
						} else {
							_, _ = cli.API().MessagesReadHistory(rctx, &tg.MessagesReadHistoryRequest{
								Peer:  peer,
								MaxID: maxID,
							})
						}
					}()
				}
			}
		}
	}

	d.mu.RLock()
	out := append([]MsgRow(nil), d.msgs[chatID]...)
	d.mu.RUnlock()
	if out == nil {
		out = []MsgRow{}
	}
	writeJSON(w, 200, out)
}

func (d *Daemon) handleSend(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat string `json:"chat"`
		Text string `json:"text"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	text := strings.TrimSpace(body.Text)
	if body.Chat == "" || text == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "chat/text kosong"})
		return
	}
	peer := d.inputPeer(body.Chat)
	if peer == nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Peer tidak dikenal"})
		return
	}
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli == nil || !ready {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Telegram belum tersambung"})
		return
	}

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	_, err := cli.API().MessagesSendMessage(ctx, &tg.MessagesSendMessageRequest{
		Peer:     peer,
		Message:  text,
		RandomID: randInt64(),
	})
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	ts := time.Now().Unix()
	id := strconv.FormatInt(ts, 10)
	d.mu.Lock()
	d.appendMessageLocked(body.Chat, MsgRow{
		ID:     "out-" + id,
		Sender: "Anda",
		Text:   text,
		When:   time.Unix(ts, 0).Local().Format("15:04"),
		TS:     ts,
		Out:    true,
	}, false)
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
	writeJSON(w, 200, map[string]any{"ok": true, "id": id})
}

func (d *Daemon) handleNewChat(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Target string `json:"target"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	uname := strings.TrimPrefix(strings.TrimSpace(body.Target), "@")
	if uname == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Masukkan @username Telegram"})
		return
	}
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli == nil || !ready {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Telegram belum tersambung"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	res, err := cli.API().ContactsResolveUsername(ctx, &tg.ContactsResolveUsernameRequest{
		Username: uname,
	})
	if err != nil {
		writeJSON(w, 404, map[string]any{"ok": false, "error": "Username tidak ditemukan: " + err.Error()})
		return
	}
	cid := peerKey(res.Peer)
	d.mu.Lock()
	d.indexEntitiesLocked(res.Users, res.Chats)
	name := uname
	isGroup := false
	if pi := d.peers[cid]; pi != nil {
		name = pi.Name
		isGroup = pi.IsGroup
	}
	if d.chats[cid] == nil {
		d.chats[cid] = &ChatRow{ID: cid, Name: name, TS: time.Now().Unix(), IsGroup: isGroup}
	}
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
	writeJSON(w, 200, map[string]any{"ok": true, "chat": cid, "name": name})
}

func (d *Daemon) handleAuthConfig(w http.ResponseWriter, r *http.Request) {
	var body struct {
		APIID   string `json:"api_id"`
		APIHash string `json:"api_hash"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	id, err := strconv.Atoi(strings.TrimSpace(body.APIID))
	hash := strings.TrimSpace(body.APIHash)
	if err != nil || id <= 0 || len(hash) < 16 {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "API ID (angka) & API Hash dari my.telegram.org harus diisi"})
		return
	}
	cfg := Config{APIID: id, APIHash: hash}
	if err := d.saveConfig(cfg); err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	d.mu.Lock()
	d.cfg = cfg
	d.mu.Unlock()
	d.startClient()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleAuthPhone(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Phone string `json:"phone"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	phone := strings.TrimSpace(body.Phone)
	if strings.HasPrefix(phone, "0") && len(phone) >= 9 {
		phone = "+62" + phone[1:]
	} else if !strings.HasPrefix(phone, "+") && len(phone) >= 9 {
		phone = "+" + phone
	}
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli == nil || !ready {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Koneksi Telegram belum siap, tunggu 2 detik"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	sent, err := cli.Auth().SendCode(ctx, phone, auth.SendCodeOptions{})
	if err != nil {
		d.setState("logged_out", "Gagal kirim kode: "+err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	var hash string
	if sc, ok := sent.(*tg.AuthSentCode); ok {
		hash = sc.PhoneCodeHash
	}
	if hash == "" {
		writeJSON(w, 500, map[string]any{"ok": false, "error": "Kode tidak dikembalikan Telegram"})
		return
	}
	d.mu.Lock()
	d.pendingPhone = phone
	d.phoneCodeHash = hash
	d.state = "need_code"
	d.lastErr = ""
	d.mu.Unlock()
	d.bump()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleAuthCode(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Code string `json:"code"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	code := strings.TrimSpace(body.Code)
	d.mu.RLock()
	cli := d.client
	phone := d.pendingPhone
	hash := d.phoneCodeHash
	d.mu.RUnlock()
	if cli == nil || phone == "" || hash == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Kirim nomor HP dulu"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	a, err := cli.Auth().SignIn(ctx, phone, code, hash)
	if errors.Is(err, auth.ErrPasswordAuthNeeded) {
		d.setState("need_password", "")
		writeJSON(w, 200, map[string]any{"ok": true, "need_password": true})
		return
	}
	if err != nil {
		d.setState("need_code", "Kode salah: "+err.Error())
		writeJSON(w, 400, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	d.onAuthSuccess(a)
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleAuthPassword(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Password string `json:"password"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	d.mu.RLock()
	cli := d.client
	d.mu.RUnlock()
	if cli == nil {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Client belum siap"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	a, err := cli.Auth().Password(ctx, body.Password)
	if err != nil {
		d.setState("need_password", "Password 2FA salah: "+err.Error())
		writeJSON(w, 400, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	d.onAuthSuccess(a)
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) onAuthSuccess(a *tg.AuthAuthorization) {
	d.mu.Lock()
	d.state = "ready"
	d.lastErr = ""
	if a != nil {
		if u, ok := a.User.(*tg.User); ok {
			d.selfName = userDisplayName(u)
			d.selfID = strconv.FormatInt(u.ID, 10)
		}
	}
	d.mu.Unlock()
	d.bump()
	go func() { _ = d.syncDialogs(context.Background()) }()
}

func (d *Daemon) handleLogout(w http.ResponseWriter, r *http.Request) {
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli != nil && ready {
		ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
		_, _ = cli.API().AuthLogOut(ctx)
		cancel()
	}
	_ = os.Remove(d.sessPath)
	_ = os.Remove(d.cachePath)
	d.mu.Lock()
	d.peers = map[string]*PeerInfo{}
	d.chats = map[string]*ChatRow{}
	d.msgs = map[string][]MsgRow{}
	d.selfName = ""
	d.selfID = ""
	d.latestNotif = nil
	d.mu.Unlock()
	d.startClient()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func writeQRPNG(token qrlogin.Token, dst string) error {
	src, err := token.Image(qr.M)
	if err != nil {
		return err
	}
	b := src.Bounds()
	w, h := b.Dx(), b.Dy()
	scale := 240 / w
	if scale < 4 {
		scale = 4
	}
	pad := 16
	out := image.NewGray(image.Rect(0, 0, w*scale+pad*2, h*scale+pad*2))
	for y := 0; y < out.Bounds().Dy(); y++ {
		for x := 0; x < out.Bounds().Dx(); x++ {
			out.SetGray(x, y, color.Gray{Y: 255})
		}
	}
	for y := 0; y < h; y++ {
		for x := 0; x < w; x++ {
			r, _, _, _ := src.At(b.Min.X+x, b.Min.Y+y).RGBA()
			var g uint8 = 255
			if r < 0x8000 {
				g = 0
			}
			for dy := 0; dy < scale; dy++ {
				for dx := 0; dx < scale; dx++ {
					out.SetGray(pad+x*scale+dx, pad+y*scale+dy, color.Gray{Y: g})
				}
			}
		}
	}
	tmp := dst + ".tmp"
	f, err := os.Create(tmp)
	if err != nil {
		return err
	}
	err = png.Encode(f, out)
	cerr := f.Close()
	if err != nil {
		_ = os.Remove(tmp)
		return err
	}
	if cerr != nil {
		_ = os.Remove(tmp)
		return cerr
	}
	return os.Rename(tmp, dst)
}

func (d *Daemon) handleAuthQR(w http.ResponseWriter, r *http.Request) {
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	ready := d.clientReady
	cfg := d.cfg
	loggedIn := d.onLoginToken
	runCtx := d.runCtx
	d.mu.Unlock()

	if cfg.APIID <= 0 || cfg.APIHash == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "Isi API ID & API Hash dulu"})
		return
	}
	if cli == nil || !ready || runCtx == nil {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Telegram belum tersambung, tunggu sebentar lalu coba lagi"})
		return
	}
	qctx, cancel := context.WithTimeout(runCtx, 3*time.Minute)
	d.mu.Lock()
	d.qrCancel = cancel
	d.lastErr = ""
	d.mu.Unlock()

	go func() {
		defer cancel()
		q := qrlogin.NewQR(cli.API(), cfg.APIID, cfg.APIHash, qrlogin.Options{
			Migrate: func(ctx context.Context, dcID int) error {
				return cli.MigrateTo(ctx, dcID)
			},
		})
		res, err := q.Auth(qctx, loggedIn, func(ctx context.Context, token qrlogin.Token) error {
			if err := writeQRPNG(token, d.qrPath); err != nil {
				return err
			}
			d.mu.Lock()
			d.state = "qr"
			d.lastErr = ""
			d.mu.Unlock()
			d.bump()
			return nil
		})
		if err != nil {
			if tgerr.Is(err, "SESSION_PASSWORD_NEEDED") {
				_ = os.Remove(d.qrPath)
				d.setState("need_password", "")
				return
			}
			if errors.Is(err, context.Canceled) {
				return
			}
			d.setState("logged_out", "QR login batal/kedaluwarsa: "+err.Error())
			return
		}
		_ = os.Remove(d.qrPath)
		d.mu.Lock()
		d.state = "ready"
		d.lastErr = ""
		if res != nil {
			if u, ok := res.User.(*tg.User); ok && u != nil {
				d.selfName = userDisplayName(u)
				d.selfID = strconv.FormatInt(u.ID, 10)
			}
		}
		d.mu.Unlock()
		d.bump()
		go func() { _ = d.syncDialogs(context.Background()) }()
	}()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleRefresh(w http.ResponseWriter, r *http.Request) {
	go func() { _ = d.syncDialogs(context.Background()) }()
	writeJSON(w, 200, map[string]any{"ok": true})
}

func main() {
	home, _ := os.UserHomeDir()
	if home == "" {
		home = "/root"
	}
	dataDir := filepath.Join(home, ".local/share/cheip/tg")
	cacheDir := filepath.Join(home, ".cache/cheip/tg")
	_ = os.MkdirAll(dataDir, 0700)
	_ = os.MkdirAll(cacheDir, 0700)

	d := &Daemon{
		dataDir:    dataDir,
		cacheDir:   cacheDir,
		configPath: filepath.Join(dataDir, "config.json"),
		sessPath:   filepath.Join(dataDir, "session.json"),
		cachePath:  filepath.Join(dataDir, "cache.json"),
		qrPath:     filepath.Join(cacheDir, "qr.png"),
		state:      "need_config",
		peers:      map[string]*PeerInfo{},
		chats:      map[string]*ChatRow{},
		msgs:       map[string][]MsgRow{},
	}
	d.rev.Store(1)
	d.loadCache()
	if d.loadConfig() {
		d.startClient()
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/status", d.handleStatus)
	mux.HandleFunc("/chats", d.handleChats)
	mux.HandleFunc("/messages", d.handleMessages)
	mux.HandleFunc("/send", d.handleSend)
	mux.HandleFunc("/newchat", d.handleNewChat)
	mux.HandleFunc("/auth/config", d.handleAuthConfig)
	mux.HandleFunc("/auth/qr", d.handleAuthQR)
	mux.HandleFunc("/auth/phone", d.handleAuthPhone)
	mux.HandleFunc("/auth/code", d.handleAuthCode)
	mux.HandleFunc("/auth/password", d.handleAuthPassword)
	mux.HandleFunc("/auth/logout", d.handleLogout)
	mux.HandleFunc("/refresh", d.handleRefresh)

	addr := "127.0.0.1:8782"
	log.Printf("cheip-tg listening on %s", addr)
	if err := http.ListenAndServe(addr, mux); err != nil {
		log.Fatalf("http server: %v", err)
	}
}
