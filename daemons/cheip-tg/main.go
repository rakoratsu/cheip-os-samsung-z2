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
	"github.com/gotd/td/telegram/downloader"
	"github.com/gotd/td/telegram/uploader"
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
	ID              string `json:"id"`
	Name            string `json:"name"`
	Last            string `json:"last"`
	When            string `json:"when"`
	TS              int64  `json:"ts"`
	Unread          int    `json:"unread"`
	IsGroup         bool   `json:"is_group"`
	Muted           bool   `json:"muted"`
	Pinned          bool   `json:"pinned"`
	Archived        bool   `json:"archived"`
	AvatarPath      string `json:"avatar_path"`
	Typing          string `json:"typing"`
	ReadOutboxMaxID int    `json:"read_outbox_max_id,omitempty"`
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
	ReplyToID   int    `json:"reply_to_id,omitempty"`
}

type PeerInfo struct {
	ID         string `json:"id"`
	Kind       string `json:"kind"` // "user" | "chat" | "channel"
	RawID      int64  `json:"raw_id"`
	AccessHash int64  `json:"access_hash"`
	Name       string `json:"name"`
	IsGroup    bool   `json:"is_group"`
	PhotoID    int64  `json:"photo_id,omitempty"`
}

type MediaRef struct {
	ChatID   string
	MsgID    string
	Location tg.InputFileLocationClass
	Ext      string
}

type DiskCache struct {
	Peers map[string]*PeerInfo `json:"peers"`
	Chats map[string]*ChatRow  `json:"chats"`
	Msgs  map[string][]MsgRow  `json:"msgs"`
}

type Daemon struct {
	dataDir    string
	cacheDir   string
	mediaDir   string
	avatarDir  string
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

	peers     map[string]*PeerInfo
	chats     map[string]*ChatRow
	msgs      map[string][]MsgRow
	mediaRefs map[string]*MediaRef // chatID+":"+msgID -> MediaRef

	dlMu       sync.Mutex
	dlInFlight map[string]bool

	avCh   chan string
	avMu   sync.Mutex
	avSeen map[string]time.Time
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

func extractUserPhotoID(u *tg.User) int64 {
	if u == nil || u.Photo == nil {
		return 0
	}
	if p, ok := u.Photo.(*tg.UserProfilePhoto); ok && p != nil {
		return p.PhotoID
	}
	return 0
}

func extractChatPhotoID(p tg.ChatPhotoClass) int64 {
	if p == nil {
		return 0
	}
	if cp, ok := p.(*tg.ChatPhoto); ok && cp != nil {
		return cp.PhotoID
	}
	return 0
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
			PhotoID:    extractUserPhotoID(u),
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
				PhotoID: extractChatPhotoID(c.Photo),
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
				PhotoID:    extractChatPhotoID(c.Photo),
			}
		}
	}
}

type tgMediaInfo struct {
	text         string
	mtype        string
	loc          tg.InputFileLocationClass
	ext          string
	autoDownload bool
}

func extractTGMedia(m *tg.Message) tgMediaInfo {
	var out tgMediaInfo
	if m == nil {
		return out
	}
	txt := strings.TrimSpace(m.Message)
	out.text = txt
	if m.Media == nil {
		return out
	}
	switch med := m.Media.(type) {
	case *tg.MessageMediaPhoto:
		out.mtype = "image"
		if out.text == "" {
			out.text = "[Foto]"
		}
		if ph, ok := med.Photo.(*tg.Photo); ok && ph != nil {
			// Pick crisp medium/large photo size ("x" / "y" / "m" / last non-stripped)
			bestType := ""
			for _, sz := range ph.Sizes {
				switch s := sz.(type) {
				case *tg.PhotoSize:
					if s.Type == "x" || s.Type == "m" || s.Type == "y" || bestType == "" {
						bestType = s.Type
					}
				case *tg.PhotoSizeProgressive:
					if s.Type == "x" || s.Type == "m" || s.Type == "y" || bestType == "" {
						bestType = s.Type
					}
				}
			}
			if bestType != "" {
				out.loc = &tg.InputPhotoFileLocation{
					ID:            ph.ID,
					AccessHash:    ph.AccessHash,
					FileReference: ph.FileReference,
					ThumbSize:     bestType,
				}
				out.ext = ".jpg"
				out.autoDownload = true
			}
		}
	case *tg.MessageMediaDocument:
		if doc, ok := med.Document.(*tg.Document); ok && doc != nil {
			var fname string
			var isVoice, isAudio, isSticker bool
			var dur int
			for _, a := range doc.Attributes {
				switch at := a.(type) {
				case *tg.DocumentAttributeFilename:
					fname = at.FileName
				case *tg.DocumentAttributeAudio:
					isAudio = true
					if at.Voice {
						isVoice = true
					}
					dur = at.Duration
				case *tg.DocumentAttributeSticker:
					isSticker = true
				}
			}
			mime := strings.ToLower(doc.MimeType)
			if isSticker && strings.Contains(mime, "webp") {
				out.mtype = "sticker"
				if out.text == "" {
					out.text = "[Stiker]"
				}
				out.loc = &tg.InputDocumentFileLocation{
					ID:            doc.ID,
					AccessHash:    doc.AccessHash,
					FileReference: doc.FileReference,
				}
				out.ext = ".webp"
				out.autoDownload = doc.Size <= 512*1024
			} else if isVoice || isAudio || strings.HasPrefix(mime, "audio/") {
				out.mtype = "audio"
				if out.text == "" {
					if dur > 0 {
						out.text = fmt.Sprintf("[Voice Note %d:%02d]", dur/60, dur%60)
					} else {
						out.text = "[Voice Note]"
					}
				}
				out.loc = &tg.InputDocumentFileLocation{
					ID:            doc.ID,
					AccessHash:    doc.AccessHash,
					FileReference: doc.FileReference,
				}
				out.ext = ".ogg"
				if strings.Contains(mime, "mpeg") || strings.Contains(mime, "mp3") {
					out.ext = ".mp3"
				} else if strings.Contains(mime, "mp4") || strings.Contains(mime, "m4a") {
					out.ext = ".m4a"
				}
				out.autoDownload = doc.Size <= 4*1024*1024
			} else if strings.HasPrefix(mime, "image/") {
				out.mtype = "image"
				if out.text == "" {
					out.text = "[Foto]"
				}
				out.loc = &tg.InputDocumentFileLocation{
					ID:            doc.ID,
					AccessHash:    doc.AccessHash,
					FileReference: doc.FileReference,
				}
				out.ext = ".jpg"
				if strings.Contains(mime, "png") {
					out.ext = ".png"
				} else if strings.Contains(mime, "webp") {
					out.ext = ".webp"
				}
				out.autoDownload = doc.Size <= 4*1024*1024
			} else if strings.HasPrefix(mime, "video/") {
				out.mtype = "video"
				if out.text == "" {
					out.text = "[Video]"
				} else {
					out.text = "[Video] " + out.text
				}
				out.loc = &tg.InputDocumentFileLocation{
					ID:            doc.ID,
					AccessHash:    doc.AccessHash,
					FileReference: doc.FileReference,
				}
				out.ext = ".mp4"
			} else {
				out.mtype = "file"
				if fname == "" {
					fname = "Dokumen"
				}
				if out.text == "" {
					out.text = "[Dokumen] " + fname
				}
				out.loc = &tg.InputDocumentFileLocation{
					ID:            doc.ID,
					AccessHash:    doc.AccessHash,
					FileReference: doc.FileReference,
				}
				ext := filepath.Ext(fname)
				if ext == "" || len(ext) > 8 {
					ext = ".bin"
				}
				out.ext = ext
			}
		} else {
			out.mtype = "file"
			if out.text == "" {
				out.text = "[Media/File]"
			}
		}
	case *tg.MessageMediaGeo, *tg.MessageMediaGeoLive:
		if out.text == "" {
			out.text = "[Lokasi]"
		}
	case *tg.MessageMediaContact:
		if out.text == "" {
			out.text = "[Kontak]"
		}
	case *tg.MessageMediaPoll:
		if out.text == "" {
			out.text = "[Polling]"
		}
	}
	return out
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

func (d *Daemon) queueAvatar(chatID string) {
	if chatID == "" {
		return
	}
	d.avMu.Lock()
	if last, ok := d.avSeen[chatID]; ok && time.Since(last) < 6*time.Hour {
		d.avMu.Unlock()
		return
	}
	d.avSeen[chatID] = time.Now()
	d.avMu.Unlock()
	select {
	case d.avCh <- chatID:
	default:
	}
}

func (d *Daemon) avatarWorker() {
	dl := downloader.NewDownloader()
	for chatID := range d.avCh {
		d.mu.RLock()
		cli := d.client
		ready := d.clientReady
		pi := d.peers[chatID]
		ch := d.chats[chatID]
		existing := ""
		if ch != nil {
			existing = ch.AvatarPath
		}
		d.mu.RUnlock()
		if cli == nil || !ready || pi == nil || pi.PhotoID == 0 {
			continue
		}
		if existing != "" {
			if st, err := os.Stat(existing); err == nil && time.Since(st.ModTime()) < 24*time.Hour {
				continue
			}
		}
		peer := d.inputPeer(chatID)
		if peer == nil {
			continue
		}
		dst := filepath.Join(d.avatarDir, sanitizeID(chatID)+".jpg")
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		_, err := dl.Download(cli.API(), &tg.InputPeerPhotoFileLocation{
			Big:     false,
			Peer:    peer,
			PhotoID: pi.PhotoID,
		}).ToPath(ctx, dst)
		cancel()
		if err == nil {
			d.mu.Lock()
			if c := d.chats[chatID]; c != nil {
				c.AvatarPath = dst
			}
			d.mu.Unlock()
			d.bump()
		}
		time.Sleep(250 * time.Millisecond)
	}
}

func (d *Daemon) downloadMedia(chatID, msgID string) (string, error) {
	key := chatID + ":" + msgID
	d.dlMu.Lock()
	if d.dlInFlight[key] {
		d.dlMu.Unlock()
		return "", nil
	}
	d.dlInFlight[key] = true
	d.dlMu.Unlock()
	defer func() {
		d.dlMu.Lock()
		delete(d.dlInFlight, key)
		d.dlMu.Unlock()
	}()

	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	ref := d.mediaRefs[key]
	// Fallback: search by msgID if chatID omitted
	if ref == nil && chatID == "" {
		for _, r := range d.mediaRefs {
			if r.MsgID == msgID {
				ref = r
				chatID = r.ChatID
				break
			}
		}
	}
	d.mu.RUnlock()
	if cli == nil || !ready {
		return "", errors.New("Telegram belum tersambung")
	}
	if ref == nil || ref.Location == nil {
		return "", errors.New("buka ulang chat untuk memuat media ini")
	}
	ext := ref.Ext
	if ext == "" {
		ext = ".bin"
	}
	dst := filepath.Join(d.mediaDir, sanitizeID(chatID+"_"+msgID)+ext)
	if st, err := os.Stat(dst); err == nil && st.Size() > 0 {
		d.setMsgMediaPath(chatID, msgID, dst)
		return dst, nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), 35*time.Second)
	defer cancel()
	if _, err := downloader.NewDownloader().Download(cli.API(), ref.Location).ToPath(ctx, dst); err != nil {
		_ = os.Remove(dst)
		return "", err
	}
	d.setMsgMediaPath(chatID, msgID, dst)
	return dst, nil
}

func (d *Daemon) setMsgMediaPath(chatID, msgID, path string) {
	d.mu.Lock()
	list := d.msgs[chatID]
	changed := false
	for i := range list {
		if list[i].ID == msgID && list[i].MediaPath != path {
			list[i].MediaPath = path
			changed = true
		}
	}
	if changed {
		d.msgs[chatID] = list
	}
	d.mu.Unlock()
	if changed {
		d.bump()
		go d.saveCache()
	}
}

func (d *Daemon) appendMessageLocked(chatID string, row MsgRow, incUnread bool) {
	list := d.msgs[chatID]
	for i, ex := range list {
		if ex.ID == row.ID {
			if row.MediaPath != "" && ex.MediaPath == "" {
				list[i].MediaPath = row.MediaPath
				d.msgs[chatID] = list
			}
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
		preview := row.Text
		if row.MediaType == "image" && !strings.HasPrefix(preview, "[Foto]") {
			preview = "[Foto] " + preview
		}
		ch.Last = preview
		ch.TS = row.TS
		ch.When = formatWhen(row.TS)
	}
	if incUnread && !row.Out {
		ch.Unread++
	}
}

func (d *Daemon) buildMsgRowLocked(chatID string, m *tg.Message, readOutboxMaxID int) (MsgRow, *MediaRef, bool) {
	mi := extractTGMedia(m)
	if mi.text == "" {
		return MsgRow{}, nil, false
	}
	sender := ""
	senderJID := ""
	if m.Out {
		sender = "Anda"
	} else if m.FromID != nil {
		senderJID = peerKey(m.FromID)
		if pi := d.peers[senderJID]; pi != nil {
			sender = pi.Name
		}
	}
	if sender == "" {
		if pi := d.peers[chatID]; pi != nil {
			sender = pi.Name
		}
	}
	ts := int64(m.Date)
	if ts <= 0 {
		ts = time.Now().Unix()
	}
	mid := strconv.Itoa(m.ID)
	var mref *MediaRef
	mpath := ""
	canDL := false
	if mi.loc != nil {
		canDL = true
		mref = &MediaRef{ChatID: chatID, MsgID: mid, Location: mi.loc, Ext: mi.ext}
		d.mediaRefs[chatID+":"+mid] = mref
		candidate := filepath.Join(d.mediaDir, sanitizeID(chatID+"_"+mid)+mi.ext)
		if st, err := os.Stat(candidate); err == nil && st.Size() > 0 {
			mpath = candidate
		}
	}
	replyToID := 0
	quoteText := ""
	if rh, ok := m.ReplyTo.(*tg.MessageReplyHeader); ok && rh != nil && rh.ReplyToMsgID > 0 {
		replyToID = rh.ReplyToMsgID
		quoteText = strings.TrimSpace(rh.QuoteText)
	}
	status := 1
	if m.Out && readOutboxMaxID > 0 && m.ID <= readOutboxMaxID {
		status = 3 // Blue double-check read
	}
	row := MsgRow{
		ID:          mid,
		Sender:      sender,
		SenderJID:   senderJID,
		Text:        mi.text,
		When:        formatWhen(ts),
		TS:          ts,
		Out:         m.Out,
		MediaType:   mi.mtype,
		MediaPath:   mpath,
		CanDownload: canDL,
		QuoteText:   quoteText,
		Status:      status,
		ReplyToID:   replyToID,
	}
	return row, mref, mi.autoDownload && mpath == ""
}

func resolveQuotes(rows []MsgRow) {
	byID := make(map[string]MsgRow, len(rows))
	for _, r := range rows {
		byID[r.ID] = r
	}
	for i := range rows {
		if rows[i].ReplyToID > 0 {
			if target, ok := byID[strconv.Itoa(rows[i].ReplyToID)]; ok {
				rows[i].QuoteSender = target.Sender
				if rows[i].QuoteText == "" {
					rows[i].QuoteText = target.Text
				}
			}
		}
	}
}

func (d *Daemon) handleIncomingTGMessage(e tg.Entities, msgClass tg.MessageClass) {
	m, ok := msgClass.(*tg.Message)
	if !ok || m == nil {
		return
	}
	cid := peerKey(m.PeerID)
	if cid == "" {
		return
	}

	d.mu.Lock()
	for _, u := range e.Users {
		k := fmt.Sprintf("u:%d", u.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "user", RawID: u.ID, AccessHash: u.AccessHash, Name: userDisplayName(u), PhotoID: extractUserPhotoID(u)}
	}
	for _, c := range e.Chats {
		k := fmt.Sprintf("c:%d", c.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "chat", RawID: c.ID, Name: c.Title, IsGroup: true, PhotoID: extractChatPhotoID(c.Photo)}
	}
	for _, c := range e.Channels {
		k := fmt.Sprintf("ch:%d", c.ID)
		d.peers[k] = &PeerInfo{ID: k, Kind: "channel", RawID: c.ID, AccessHash: c.AccessHash, Name: c.Title, IsGroup: true, PhotoID: extractChatPhotoID(c.Photo)}
	}
	readMax := 0
	silent := false
	if ch := d.chats[cid]; ch != nil {
		readMax = ch.ReadOutboxMaxID
		silent = ch.Muted || ch.Archived
	}
	row, _, wantDL := d.buildMsgRowLocked(cid, m, readMax)
	if row.Text == "" {
		d.mu.Unlock()
		return
	}
	d.appendMessageLocked(cid, row, true)
	resolveQuotes(d.msgs[cid])
	if !m.Out && !silent {
		title := row.Sender
		if pi := d.peers[cid]; pi != nil && pi.Name != "" {
			title = pi.Name
		}
		d.latestNotif = &NotifInfo{
			ID:     row.ID,
			ChatID: cid,
			Title:  title,
			Body:   row.Text,
			TS:     row.TS,
		}
	}
	d.mu.Unlock()
	d.bump()
	d.queueAvatar(cid)
	go d.saveCache()

	if wantDL {
		go func() {
			_, _ = d.downloadMedia(cid, row.ID)
		}()
	}
}

func (d *Daemon) syncDialogsFolder(ctx context.Context, cli *telegram.Client, folderID int, limit int) error {
	cctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	req := &tg.MessagesGetDialogsRequest{
		OffsetPeer: &tg.InputPeerEmpty{},
		Limit:      limit,
	}
	req.SetFolderID(folderID)
	res, err := cli.API().MessagesGetDialogs(cctx, req)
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

	nowSec := int(time.Now().Unix())
	var avQueue []string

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
			mi := extractTGMedia(m)
			lastText = mi.text
			lastTS = int64(m.Date)
		}
		muted := dl.NotifySettings.Silent || dl.NotifySettings.MuteUntil > nowSec
		archived := folderID == 1 || dl.FolderID == 1
		existingAv := ""
		if old := d.chats[cid]; old != nil {
			existingAv = old.AvatarPath
		}
		d.chats[cid] = &ChatRow{
			ID:              cid,
			Name:            name,
			Last:            lastText,
			When:            formatWhen(lastTS),
			TS:              lastTS,
			Unread:          dl.UnreadCount,
			IsGroup:         isGroup,
			Muted:           muted,
			Pinned:          dl.Pinned && !archived,
			Archived:        archived,
			AvatarPath:      existingAv,
			ReadOutboxMaxID: dl.ReadOutboxMaxID,
		}
		if len(avQueue) < 25 && !archived {
			avQueue = append(avQueue, cid)
		}
	}
	d.mu.Unlock()
	for _, j := range avQueue {
		d.queueAvatar(j)
	}
	return nil
}

func (d *Daemon) syncDialogs(ctx context.Context) error {
	d.mu.RLock()
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if cli == nil || !ready {
		return errors.New("client belum terhubung")
	}
	err0 := d.syncDialogsFolder(ctx, cli, 0, 70)
	_ = d.syncDialogsFolder(ctx, cli, 1, 30)
	d.bump()
	go d.saveCache()
	return err0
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
			AppVersion:    "2.0.0",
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
	archived := 0
	for _, c := range d.chats {
		if c.Archived {
			archived++
		} else if !c.Muted {
			unread += c.Unread
		}
	}
	d.mu.RUnlock()

	writeJSON(w, 200, StatusResp{
		State:         st,
		SelfName:      selfName,
		SelfID:        selfID,
		QRPath:        d.qrPath,
		Error:         errMsg,
		UnreadTotal:   unread,
		ArchivedCount: archived,
		Rev:           d.rev.Load(),
		LatestNotif:   notif,
	})
}

func (d *Daemon) handleChats(w http.ResponseWriter, r *http.Request) {
	q := strings.TrimSpace(strings.ToLower(r.URL.Query().Get("q")))
	tab := strings.TrimSpace(r.URL.Query().Get("tab"))
	if tab == "" {
		tab = "all"
	}
	d.mu.RLock()
	out := make([]ChatRow, 0, len(d.chats))
	for _, c := range d.chats {
		if q != "" {
			if !strings.Contains(strings.ToLower(c.Name), q) && !strings.Contains(strings.ToLower(c.Last), q) {
				continue
			}
		} else {
			switch tab {
			case "archived":
				if !c.Archived {
					continue
				}
			case "unread":
				if c.Archived || c.Unread <= 0 {
					continue
				}
			case "groups":
				if c.Archived || !c.IsGroup {
					continue
				}
			default:
				if c.Archived {
					continue
				}
			}
		}
		cp := *c
		cp.When = formatWhen(cp.TS)
		if cp.AvatarPath != "" {
			if _, err := os.Stat(cp.AvatarPath); err != nil {
				cp.AvatarPath = ""
			}
		}
		out = append(out, cp)
	}
	d.mu.RUnlock()
	sort.Slice(out, func(i, j int) bool {
		if out[i].Pinned != out[j].Pinned {
			return out[i].Pinned
		}
		return out[i].TS > out[j].TS
	})
	if len(out) > 100 {
		out = out[:100]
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

	var autoDL []string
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
				readMax := 0
				if ch := d.chats[chatID]; ch != nil {
					readMax = ch.ReadOutboxMaxID
				}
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
					row, _, wantDL := d.buildMsgRowLocked(chatID, m, readMax)
					if row.Text == "" {
						continue
					}
					if wantDL && (row.MediaType == "image" || row.MediaType == "sticker") && len(autoDL) < 6 {
						autoDL = append(autoDL, row.ID)
					}
					rows = append(rows, row)
				}
				sort.Slice(rows, func(i, j int) bool { return rows[i].TS < rows[j].TS })
				resolveQuotes(rows)
				d.msgs[chatID] = rows
				if ch := d.chats[chatID]; ch != nil && ch.Unread > 0 {
					ch.Unread = 0
					d.bump()
				}
				d.mu.Unlock()
				go d.saveCache()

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

	d.queueAvatar(chatID)
	if len(autoDL) > 0 {
		go func(ids []string) {
			for _, id := range ids {
				_, _ = d.downloadMedia(chatID, id)
			}
		}(autoDL)
	}

	d.mu.RLock()
	out := append([]MsgRow(nil), d.msgs[chatID]...)
	d.mu.RUnlock()
	if out == nil {
		out = []MsgRow{}
	}
	writeJSON(w, 200, out)
}

func (d *Daemon) handleChatMute(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat  string `json:"chat"`
		Muted bool   `json:"muted"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Chat == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	d.mu.Lock()
	if ch := d.chats[body.Chat]; ch != nil {
		ch.Muted = body.Muted
	}
	cli := d.client
	ready := d.clientReady
	d.mu.Unlock()
	d.bump()
	go d.saveCache()

	if cli != nil && ready {
		if peer := d.inputPeer(body.Chat); peer != nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				ns := tg.InputPeerNotifySettings{}
				if body.Muted {
					ns.SetMuteUntil(2147483647)
					ns.SetSilent(true)
				} else {
					ns.SetMuteUntil(0)
					ns.SetSilent(false)
				}
				_, _ = cli.API().AccountUpdateNotifySettings(ctx, &tg.AccountUpdateNotifySettingsRequest{
					Peer:     &tg.InputNotifyPeer{Peer: peer},
					Settings: ns,
				})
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
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Chat == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	d.mu.Lock()
	if ch := d.chats[body.Chat]; ch != nil {
		ch.Pinned = body.Pinned
	}
	cli := d.client
	ready := d.clientReady
	d.mu.Unlock()
	d.bump()
	go d.saveCache()

	if cli != nil && ready {
		if peer := d.inputPeer(body.Chat); peer != nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				req := &tg.MessagesToggleDialogPinRequest{
					Peer: &tg.InputDialogPeer{Peer: peer},
				}
				req.SetPinned(body.Pinned)
				_, _ = cli.API().MessagesToggleDialogPin(ctx, req)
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
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Chat == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "invalid json"})
		return
	}
	d.mu.Lock()
	if ch := d.chats[body.Chat]; ch != nil {
		ch.Archived = body.Archived
		if body.Archived {
			ch.Pinned = false
		}
	}
	cli := d.client
	ready := d.clientReady
	d.mu.Unlock()
	d.bump()
	go d.saveCache()

	if cli != nil && ready {
		if peer := d.inputPeer(body.Chat); peer != nil {
			go func() {
				ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
				defer cancel()
				fid := 0
				if body.Archived {
					fid = 1
				}
				_, _ = cli.API().FoldersEditPeerFolders(ctx, []tg.InputFolderPeer{
					{Peer: peer, FolderID: fid},
				})
			}()
		}
	}
	writeJSON(w, 200, map[string]any{"ok": true, "archived": body.Archived})
}

func (d *Daemon) handleSend(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat        string `json:"chat"`
		Text        string `json:"text"`
		ReplyID     string `json:"reply_id"`
		ReplySender string `json:"reply_sender"`
		ReplyText   string `json:"reply_text"`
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

	req := &tg.MessagesSendMessageRequest{
		Peer:     peer,
		Message:  text,
		RandomID: randInt64(),
	}
	replyInt := 0
	if body.ReplyID != "" {
		if rid, err := strconv.Atoi(body.ReplyID); err == nil && rid > 0 {
			replyInt = rid
			req.SetReplyTo(&tg.InputReplyToMessage{ReplyToMsgID: rid})
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	_, err := cli.API().MessagesSendMessage(ctx, req)
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	ts := time.Now().Unix()
	id := strconv.FormatInt(ts, 10)
	d.mu.Lock()
	d.appendMessageLocked(body.Chat, MsgRow{
		ID:          "out-" + id,
		Sender:      "Anda",
		Text:        text,
		When:        formatWhen(ts),
		TS:          ts,
		Out:         true,
		QuoteSender: body.ReplySender,
		QuoteText:   body.ReplyText,
		ReplyToID:   replyInt,
		Status:      1,
	}, false)
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
	writeJSON(w, 200, map[string]any{"ok": true, "id": id})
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
		writeJSON(w, 400, map[string]any{"ok": false, "error": "chat/file kosong"})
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
	st, err := os.Stat(body.Path)
	if err != nil || st.IsDir() {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "File tidak ditemukan"})
		return
	}
	if st.Size() > 25*1024*1024 {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "File terlalu besar (maks 25 MB)"})
		return
	}

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	uploaded, err := uploader.NewUploader(cli.API()).FromPath(ctx, body.Path)
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal upload ke Telegram: " + err.Error()})
		return
	}
	ext := strings.ToLower(filepath.Ext(body.Path))
	fn := filepath.Base(body.Path)
	var media tg.InputMediaClass
	var mtype, txt string
	if ext == ".jpg" || ext == ".jpeg" || ext == ".png" || ext == ".webp" {
		media = &tg.InputMediaUploadedPhoto{File: uploaded}
		mtype = "image"
		txt = strings.TrimSpace(body.Caption)
		if txt == "" {
			txt = "[Foto]"
		}
	} else {
		mime := "application/octet-stream"
		if ext == ".pdf" {
			mime = "application/pdf"
		} else if ext == ".mp4" {
			mime = "video/mp4"
		} else if ext == ".mp3" {
			mime = "audio/mpeg"
		}
		media = &tg.InputMediaUploadedDocument{
			File:     uploaded,
			MimeType: mime,
			Attributes: []tg.DocumentAttributeClass{
				&tg.DocumentAttributeFilename{FileName: fn},
			},
		}
		mtype = "file"
		txt = "[Dokumen] " + fn
	}

	_, err = cli.API().MessagesSendMedia(ctx, &tg.MessagesSendMediaRequest{
		Peer:     peer,
		Media:    media,
		Message:  strings.TrimSpace(body.Caption),
		RandomID: randInt64(),
	})
	if err != nil {
		writeJSON(w, 500, map[string]any{"ok": false, "error": "Gagal kirim media: " + err.Error()})
		return
	}
	ts := time.Now().Unix()
	id := "out-" + strconv.FormatInt(ts, 10)
	d.mu.Lock()
	d.appendMessageLocked(body.Chat, MsgRow{
		ID:        id,
		Sender:    "Anda",
		Text:      txt,
		When:      formatWhen(ts),
		TS:        ts,
		Out:       true,
		MediaType: mtype,
		MediaPath: body.Path,
		Status:    1,
	}, false)
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
	writeJSON(w, 200, map[string]any{"ok": true, "id": id})
}

func (d *Daemon) handleMediaDownload(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Chat string `json:"chat"`
		ID   string `json:"id"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.ID == "" {
		writeJSON(w, 400, map[string]any{"ok": false, "error": "missing id"})
		return
	}
	path, err := d.downloadMedia(body.Chat, body.ID)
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
	home, _ := os.UserHomeDir()
	if home == "" {
		home = "/root"
	}
	outDir := filepath.Join(home, "Pictures", "Telegram")
	_ = os.MkdirAll(outDir, 0755)
	ext := filepath.Ext(body.Path)
	if ext == "" {
		ext = ".jpg"
	}
	dst := filepath.Join(outDir, "TG-"+time.Now().Format("20060102-150405")+ext)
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
	cli := d.client
	ready := d.clientReady
	d.mu.RUnlock()
	if mid, err := strconv.Atoi(body.ID); err == nil && mid > 0 && cli != nil && ready {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		peer := d.inputPeer(body.Chat)
		if chPeer, ok := peer.(*tg.InputPeerChannel); ok {
			_, _ = cli.API().ChannelsDeleteMessages(ctx, &tg.ChannelsDeleteMessagesRequest{
				Channel: &tg.InputChannel{ChannelID: chPeer.ChannelID, AccessHash: chPeer.AccessHash},
				ID:      []int{mid},
			})
		} else {
			req := &tg.MessagesDeleteMessagesRequest{ID: []int{mid}}
			req.SetRevoke(body.ForEveryone)
			_, _ = cli.API().MessagesDeleteMessages(ctx, req)
		}
		cancel()
	}
	d.mu.Lock()
	if list, ok := d.msgs[body.Chat]; ok {
		kept := make([]MsgRow, 0, len(list))
		for _, m := range list {
			if m.ID != body.ID {
				kept = append(kept, m)
			}
		}
		d.msgs[body.Chat] = kept
	}
	d.mu.Unlock()
	d.bump()
	go d.saveCache()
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
	d.queueAvatar(cid)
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
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	ready := d.clientReady
	d.mu.Unlock()
	if cli == nil || !ready {
		writeJSON(w, 503, map[string]any{"ok": false, "error": "Telegram belum terhubung, tunggu sebentar"})
		return
	}

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	sent, err := cli.Auth().SendCode(ctx, phone, auth.SendCodeOptions{})
	if err != nil {
		d.setState("logged_out", "Gagal kirim kode OTP: "+err.Error())
		writeJSON(w, 500, map[string]any{"ok": false, "error": err.Error()})
		return
	}
	var hash string
	switch s := sent.(type) {
	case *tg.AuthSentCode:
		hash = s.PhoneCodeHash
	default:
		writeJSON(w, 500, map[string]any{"ok": false, "error": "Respon kode tidak didukung"})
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
	res, err := cli.Auth().SignIn(ctx, phone, code, hash)
	if err != nil {
		if errors.Is(err, auth.ErrPasswordAuthNeeded) {
			d.setState("need_password", "")
			writeJSON(w, 200, map[string]any{"ok": true, "need_password": true})
			return
		}
		d.setState("need_code", "Kode salah/kedaluwarsa: "+err.Error())
		writeJSON(w, 400, map[string]any{"ok": false, "error": err.Error()})
		return
	}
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
		writeJSON(w, 503, map[string]any{"ok": false, "error": "client belum siap"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	res, err := cli.Auth().Password(ctx, body.Password)
	if err != nil {
		d.setState("need_password", "Password 2FA salah: "+err.Error())
		writeJSON(w, 400, map[string]any{"ok": false, "error": err.Error()})
		return
	}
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
	writeJSON(w, 200, map[string]any{"ok": true})
}

func (d *Daemon) handleLogout(w http.ResponseWriter, r *http.Request) {
	d.mu.Lock()
	if d.qrCancel != nil {
		d.qrCancel()
		d.qrCancel = nil
	}
	cli := d.client
	cancel := d.runCancel
	d.mu.Unlock()

	if cli != nil {
		ctx, c := context.WithTimeout(context.Background(), 5*time.Second)
		_, _ = cli.API().AuthLogOut(ctx)
		c()
	}
	if cancel != nil {
		cancel()
	}
	_ = os.Remove(d.sessPath)
	_ = os.Remove(d.cachePath)
	_ = os.Remove(d.qrPath)
	d.mu.Lock()
	d.peers = map[string]*PeerInfo{}
	d.chats = map[string]*ChatRow{}
	d.msgs = map[string][]MsgRow{}
	d.mediaRefs = map[string]*MediaRef{}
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
	mediaDir := filepath.Join(cacheDir, "media")
	avatarDir := filepath.Join(cacheDir, "avatars")
	_ = os.MkdirAll(dataDir, 0700)
	_ = os.MkdirAll(mediaDir, 0700)
	_ = os.MkdirAll(avatarDir, 0700)

	d := &Daemon{
		dataDir:    dataDir,
		cacheDir:   cacheDir,
		mediaDir:   mediaDir,
		avatarDir:  avatarDir,
		configPath: filepath.Join(dataDir, "config.json"),
		sessPath:   filepath.Join(dataDir, "session.json"),
		cachePath:  filepath.Join(dataDir, "cache.json"),
		qrPath:     filepath.Join(cacheDir, "qr.png"),
		state:      "need_config",
		peers:      map[string]*PeerInfo{},
		chats:      map[string]*ChatRow{},
		msgs:       map[string][]MsgRow{},
		mediaRefs:  map[string]*MediaRef{},
		dlInFlight: map[string]bool{},
		avCh:       make(chan string, 128),
		avSeen:     map[string]time.Time{},
	}
	d.rev.Store(1)
	go d.avatarWorker()
	d.loadCache()
	if d.loadConfig() {
		d.startClient()
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/status", d.handleStatus)
	mux.HandleFunc("/chats", d.handleChats)
	mux.HandleFunc("/messages", d.handleMessages)
	mux.HandleFunc("/send", d.handleSend)
	mux.HandleFunc("/send_media", d.handleSendMedia)
	mux.HandleFunc("/newchat", d.handleNewChat)
	mux.HandleFunc("/chat/mute", d.handleChatMute)
	mux.HandleFunc("/chat/pin", d.handleChatPin)
	mux.HandleFunc("/chat/archive", d.handleChatArchive)
	mux.HandleFunc("/media/download", d.handleMediaDownload)
	mux.HandleFunc("/media/save", d.handleMediaSave)
	mux.HandleFunc("/message/delete", d.handleDeleteMsg)
	mux.HandleFunc("/auth/config", d.handleAuthConfig)
	mux.HandleFunc("/auth/qr", d.handleAuthQR)
	mux.HandleFunc("/auth/phone", d.handleAuthPhone)
	mux.HandleFunc("/auth/code", d.handleAuthCode)
	mux.HandleFunc("/auth/password", d.handleAuthPassword)
	mux.HandleFunc("/auth/logout", d.handleLogout)
	mux.HandleFunc("/refresh", d.handleRefresh)

	addr := "127.0.0.1:8782"
	log.Printf("cheip-tg v2 listening on %s", addr)
	if err := http.ListenAndServe(addr, mux); err != nil {
		log.Fatalf("http server: %v", err)
	}
}
