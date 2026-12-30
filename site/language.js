const copy = {
  nativeMissingToken: ["Reopen the dashboard by running engawa web in your terminal.", "ターミナルから engawa web を実行して開き直してください。"],
  nativeConnecting: ["Connecting to the local Engawa node…", "この端末の engawa に接続中…"],
  nativeFailed: ["Could not connect to the local Engawa node.", "この端末の engawa に接続できませんでした。"],
  invalidInvite: ["This invitation is invalid. Ask the person who invited you for a new link.", "招待リンクが正しくありません。招待した人から新しいリンクを受け取ってください。"],
  storageError: ["Could not read or save this browser’s veranda list. Allow site data and try again.", "このブラウザーの縁側一覧を読み書きできませんでした。サイトデータの保存を許可して、もう一度お試しください。"],
  lockError: ["This browser cannot host safely. Open the veranda in a browser that supports Web Locks.", "このブラウザーでは安全にホストできません。Web Locks に対応したブラウザーで開いてください。"],
  withTrip: ["{0} · With tripcode", "{0} · トリップあり"],
  anonymous: ["Anonymous", "名無しさん"],
  identityLoad: ["Could not read your saved handle. Posts will be anonymous until you save it again.", "保存した投稿名を読み込めません。設定を保存し直すまでは匿名で投稿します。"],
  invalidHandle: ["Use up to 48 bytes, with no surrounding spaces, control characters, or symbols such as ◆.", "48バイト以内で、前後の空白や制御文字、◆ などの記号を含まない名前を入力してください。"],
  identitySave: ["Could not save settings. Allow this site to store data.", "設定を保存できませんでした。サイトデータの保存を許可してください。"],
  identitySaved: ["Saved. Your next post will use this identity.", "保存しました。次の投稿から適用します。"],
  portableSaved: ["Saved this veranda’s portable tripcode. To sign posts, enable the tripcode next to your handle.", "この縁側のポータブルトリップを保存しました。投稿に付けるには投稿名の下でトリップを有効にしてください。"],
  portableForgotten: ["Restored this veranda’s default tripcode. Earlier posts are unchanged.", "この縁側を元のトリップに戻しました。過去の投稿は変わりません。"],
  archiveSaved: ["Saved history settings for this browser.", "このブラウザーの履歴設定を保存しました。"],
  secure: ["Open this site using a secure connection (HTTPS).", "安全な接続（HTTPS）で開いてください。"],
  loadRuntime: ["Could not load the browser client. Reload this page.", "参加機能を読み込めませんでした。ページを再読み込みしてください。"],
  noHistory: ["No history · Posts are not saved on this device or synced.", "履歴なし · 発言を端末に保存せず、履歴の同期もしません。"],
  localPolicy: ["This device keeps up to {1} posts from the last {0} days", "この端末の保存は直近{0}日・最大{1}件"],
  usesPolicy: ["This device uses its local history settings", "端末の履歴設定に従って保存"],
  historyPolicy: ["With history · {0}. At most the last 30 days (up to 1,000 posts) and withdrawal notices are synced.", "履歴あり · {0}。同期は直近30日・最大1000件と取り消し通知だけです。"],
  choose: ["Choose a veranda", "縁側を選ぶ"],
  room: ["Room", "部屋"],
  joinRoom: ["Join this room", "この部屋に参加する"],
  joinRooms: ["Open the room list", "部屋一覧に参加する"],
  retryVeranda: ["Reconnect to the veranda", "縁側に接続し直す"],
  retryRoom: ["Reconnect to the room", "部屋に接続し直す"],
  retryConnection: ["Reconnect", "再接続"],
  leaveRoom: ["Leave room and return to rooms", "退室して部屋一覧へ"],
  backRooms: ["← Rooms", "← 部屋一覧"],
  deselect: ["Clear selection", "選択を解除"],
  leaveDeselect: ["Leave room and clear selection", "退室して選択を解除"],
  switchLiveRoom: ["Leave this room? You won't receive new posts here while you're away.", "この部屋を移動しますか？ 不在中の発言は受信できません。"],
  bytes: ["{0} / 1024 bytes", "{0} / 1024 バイト"],
  disconnectFailed: ["Could not confirm disconnection. Reload this page.", "切断を確認できません。ページを再読み込みしてください。"],
  stopHost: ["Stop hosting “{0}”? Friends will no longer be able to connect using this device’s invitation.", "「{0}」のホストを終了しますか？ 友だちはこの端末の招待リンクで接続できなくなります。"],
  roomsTarget: ["{0} / Rooms", "{0} / 部屋一覧"],
  perRoomPolicy: ["Each room has its own history policy. Check the room list before entering.", "履歴の有無は部屋ごとに異なります。部屋一覧で確認してから入室できます。"],
  privateWarning: ["Invite only. Even a room invitation grants access to the entire veranda. Links can be forwarded.", "招待制です。部屋への招待でも縁側全体に入れます。招待リンクは転送できます。"],
  publicWarning: ["Rooms on this veranda are public.", "この縁側の部屋は公開です。"],
  offline: ["Not connected", "未接続"],
  chatConnected: ["Connected", "接続済み"],
  chatNoPeers: ["No peers", "ピアなし"],
  checkingInvite: ["Checking invitation…", "招待リンクを確認しています…"],
  reviewInvite: ["Not connected · Review the invitation before joining.", "未接続 · 招待の内容を確認してください。"],
  publicCurrent: ["Current veranda · Public", "現在の縁側 · 公開"],
  publicOpen: ["Public · Anyone can join", "公開 · 誰でも参加できます"],
  back: ["Return", "戻る"],
  joinPublic: ["Join みんなの縁側", "みんなの縁側に参加する"],
  pickerConnected: ["Your connection stays open while you browse this list.", "一覧を見ている間も接続は続きます。"],
  pickerDisconnected: ["You can join the public veranda without an invitation.", "招待リンクがなくても、公開の縁側に参加できます。"],
  hosting: ["Hosting on this device", "この端末がホスト"],
  hostSaved: ["Host key saved", "ホスト鍵を保存済み"],
  joined: ["Joined veranda", "参加先"],
  current: ["Current veranda", "現在の縁側"],
  unsaved: ["Not saved", "未保存"],
  private: ["Invite only", "招待制"],
  open: ["Open", "開く"],
  rename: ["Rename", "名前を変更"],
  forget: ["Forget", "忘れる"],
  publicWithoutSaving: ["{0} You can still join the public veranda without saving it.", "{0} 公開の縁側には保存せずに参加できます。"],
  aliasPrompt: ["Display name on this device (up to 96 bytes)", "この端末での表示名（96バイト以内）"],
  invalidAlias: ["Use 1–96 bytes with no control characters for the display name.", "表示名は制御文字を含まない1〜96バイトで入力してください。"],
  loseHostKey: [" This device will lose its host key and cannot host this veranda again.", "この端末のホスト鍵が失われ、同じホストとして開き直せません。"],
  forgetConfirm: ["Forget “{0}” on this device?{1} Saved posts and your current connection are not affected.", "「{0}」を一覧から忘れますか？{1} 保存済みの発言と現在の接続は消えません。"],
  badRecord: ["The saved veranda details do not match. Forget this entry and ask for a new invitation.", "保存した縁側の情報が一致しません。一覧から忘れて、新しい招待を受け取ってください。"],
  checkingVeranda: ["Checking veranda…", "縁側を確認しています…"],
  noNetwork: ["No network connection.", "ネットワークに接続していません。"],
  previousConnection: ["Could not confirm the previous connection closed. Reload this page.", "前の接続の終了を確認できません。ページを再読み込みしてください。"],
  openFailed: ["Could not open the veranda.", "縁側を開けませんでした。"],
  withdraw: ["Withdraw", "取り消す"],
  mine: ["You", "自分"],
  messageActions: ["Actions", "操作"],
  reply: ["Reply", "返信"],
  repost: ["Repost", "再投稿"],
  mention: ["Mention", "メンション"],
  replyTo: ["Reply to: {0}", "返信先：{0}"],
  repostOf: ["Repost of: {0}", "再投稿元：{0}"],
  mentions: ["Mentions: {0}", "メンション：{0}"],
  mentionLimit: ["Up to 8 mentions per post.", "メンションは1件につき8人までです。"],
  mentionTextLimit: ["Posts may contain up to 1024 bytes of text.", "本文は1024バイトまでです。"],
  mentioned: ["Mentioned you", "あなたへのメンション"],
  unavailablePost: ["Unavailable post", "参照できない発言"],
  attachedImage: ["Attached image", "添付画像"],
  showImage: ["Show image", "画像を表示"],
  hideImage: ["Hide image", "画像を隠す"],
  imageLimit: ["Choose a PNG, JPEG, GIF or WebP image up to 10 MiB and 4096 pixels per side.", "10 MiB以下、各辺4096ピクセル以下のPNG・JPEG・GIF・WebP画像を選んでください。"],
  readingImage: ["Reading image…", "画像を読み込み中…"],
  loadingImage: ["Loading image…", "画像を取得中…"],
  loadingThumbnail: ["Loading preview…", "プレビューを取得中…"],
  thumbnailUnavailable: ["Preview unavailable. You can still request the full image.", "プレビューを取得できません。本体の画像の取得は試せます。"],
  imageUnavailable: ["Image unavailable. A peer holding it may be offline. Try again later.", "画像を取得できません。画像を保持する参加者がオフラインかもしれません。時間をおいて再試行してください。"],
  imageReadError: ["Could not read image.", "画像を読み込めませんでした。"],
  uploadAvatar: ["Upload avatar", "プロフィール画像をアップロード"],
  replaceAvatar: ["Replace avatar", "プロフィール画像を変更"],
  savingAvatar: ["Saving avatar…", "プロフィール画像を保存中…"],
  avatarSaved: ["Avatar saved.", "プロフィール画像を保存しました。"],
  avatarRemoved: ["Avatar removed.", "プロフィール画像を削除しました。"],
  avatarFailed: ["Could not save your avatar. Check the image and try again.", "プロフィール画像を保存できませんでした。画像を確認して再度お試しください。"],
  avatarRemoveFailed: ["Could not remove your avatar. Try again.", "プロフィール画像を削除できませんでした。再度お試しください。"],
  imageLoadError: ["Could not display image.", "画像を表示できませんでした。"],
  senderOptions: ["Sender options", "投稿者の操作"],
  postingKey: ["Room posting key", "この部屋の投稿鍵"],
  mute: ["Mute sender", "ミュートする"],
  block: ["Block sender", "ブロックする"],
  allow: ["Allow sender", "投稿者の制限を解除"],
  remove_word: ["Remove filter", "NGワードを削除"],
  muted: ["Muted sender", "ミュート中の投稿者"],
  blocked: ["Blocked sender", "ブロック中の投稿者"],
  words: ["Hidden text", "NGワード"],
  blockConfirm: ["Block this posting key in #{0}?\n\n{1}\n\nTheir posts will be hidden here. New bodies from this key will be dropped, and this browser will not share their posts through room history. Other participants are not affected.", "「#{0}」でこの投稿鍵をブロックしますか？\n\n{1}\n\nこの投稿者の発言を隠し、新たに届く本文を破棄します。このブラウザーからは、この投稿者の発言を部屋の履歴として共有しません。他の参加者には影響しません。"],
  rulesSaved: ["Saved this room’s filters in this browser.", "このブラウザーにこの部屋のルールを保存しました。"],
  history: ["With history · Syncs up to 1,000 posts from the last 30 days", "履歴あり · 同期は直近30日・最大1000件"],
  live: ["Live only · No history", "その場だけ · 履歴なし"],
  shortHistory: ["History", "履歴あり"],
  shortLive: ["Live only", "その場だけ"],
  confirmedDevice: ["Connection confirmed: {0} device", "接続確認：{0}端末"],
  confirmedDevices: ["Connection confirmed: {0} devices", "接続確認：{0}端末"],
  emptyRooms: ["No rooms yet. Create the first room, or wait for another participant to open one.", "まだ部屋がありません。最初の部屋を作るか、他の参加者が部屋を開くのを待ってください。"],
  allRoomsHidden: ["All known rooms are hidden on this device. Open Hidden rooms below to restore one, or create a new room.", "わかっている部屋はこの端末ですべて非表示です。下の「非表示の部屋」から戻すか、新しく部屋を作れます。"],
  directoryHint: ["History: syncs up to 1,000 posts from the last 30 days. Live only: no history. You can enter even at zero. Counts reflect devices observed in this room over P2P, not people or a complete total. Other devices may still be counted after leaving or disconnecting, until their signed notices expire (about 90 seconds).", "履歴あり：直近30日・最大1000件を同期。その場だけ：履歴なし。0端末でも入室できます。接続確認はP2Pで観測できた入室中の端末数で、人数や全参加端末の確定値ではありません。他の端末が離室・切断しても、署名付き通知が失効するまで（約90秒）表示に残ることがあります。"],
  directoryHintEmpty: ["Create the first room, or share this veranda’s invitation before opening a room.", "最初の部屋を作るか、部屋を開く前にこの縁側の招待リンクを共有できます。"],
  directoryHintHidden: ["All known rooms are in Hidden rooms below.", "わかっている部屋は下の「非表示の部屋」にあります。"],
  promptChooseTitle: ["Choose a room", "部屋を選んでください"],
  promptChooseBody: ["Check a room’s history setting in the list on the left before entering.", "左の部屋一覧から履歴の設定を確認して入室できます。"],
  promptEmptyTitle: ["Create the first room", "最初の部屋を作りましょう"],
  promptEmptyBody: ["This veranda has no rooms yet. Create a room to start chatting, or share the veranda invitation first.", "この縁側にはまだ部屋がありません。部屋を作って会話を始めるか、先に縁側の招待リンクを共有できます。"],
  promptHiddenTitle: ["All rooms are hidden", "すべての部屋が非表示です"],
  promptHiddenBody: ["Open Hidden rooms in the list on the left to restore a room, or create a new one.", "左の一覧にある「非表示の部屋」から部屋を戻すか、新しく部屋を作れます。"],
  roomRowSettings: ["My display settings for #{0}", "「#{0}」の自分用表示設定"],
  roomNormal: ["Shown in the room list", "部屋一覧に表示中"],
  roomMuted: ["Muted on this device", "この端末でミュート中"],
  roomBlocked: ["Blocked on this device", "この端末でブロック中"],
  officialName: ["Official room name: {0}", "正式な部屋名：{0}"],
  blockRoomConfirm: ["Block this room on this device?\n\n{0}\n{1}", "この端末でこの部屋をブロックしますか？\n\n{0}\n{1}"],
  prefSaved: ["Saved on this device.", "この端末に保存しました。"],
  hostInUse: ["Another tab is hosting this veranda. Close that tab before reconnecting.", "この縁側は別のタブで開いています。そちらを閉じてから接続し直してください。"],
  cancelled: ["Connection cancelled.", "接続を中止しました。"],
  publicConnecting: ["Opening the public veranda and looking for participants…", "公開の縁側を開いて参加者を探しています…"],
  hostConnecting: ["Opening the veranda on this device…", "この端末で縁側を開いています…"],
  verandaConnecting: ["Connecting to the veranda. The person who invited you must have it open.", "縁側に接続中 · 招待した人がこの縁側を開いている必要があります。"],
  roomConnecting: ["Connecting. Make sure the person who invited you has the room open.", "接続中 · 招待した人が部屋を開いているか確認してください。"],
  publicFailed: ["Could not open the public veranda. Try reconnecting.", "公開の縁側を開けませんでした。接続し直してください。"],
  hostFailed: ["Could not open the veranda on this device.", "この端末で縁側を開けませんでした。"],
  verandaFailed: ["Could not connect to the veranda. Check that the person who invited you is online, then reconnect.", "縁側に接続できませんでした。招待した人がオンラインか確認して、接続し直してください。"],
  roomFailed: ["Could not connect. Check that the person who invited you is in the room, then reconnect.", "接続できませんでした。招待した人が部屋にいるか確認し、接続し直してください。"],
  invalidVerandaName: ["Use 1–96 bytes for the veranda name.", "縁側の名前は1〜96バイトで入力してください。"],
  verandaSaved: ["Saved to your verandas on this device.", "この端末の「自分の縁側」に保存しました。"],
  closeConfirm: ["Close “{0}”? This is permanent. Posts already received will not be deleted.", "「{0}」を閉じますか？ 元に戻せません。すでに届いた発言は削除されません。"],
  copied: ["Copied the veranda invitation. Share it only with people you trust.", "縁側の招待リンクをコピーしました。信頼できる相手に渡してください。"],
  manualCopy: ["Press and hold or select the link below to copy it.", "下の招待リンクを長押しするか、選択してコピーしてください。"],
  languageNotSaved: ["Language changed for this page only. Allow site data to save your preference.", "このページの言語を変更しました。設定を保存するにはサイトデータの保存を許可してください。"],
  actionFailed: ["Could not complete the action. Try again.", "操作を完了できませんでした。もう一度お試しください。"],
  blockedDirectory: ["Close other tabs and reopen the veranda list.", "他のタブを閉じてから、縁側一覧を開き直してください。"],
  writeDirectory: ["Could not change the veranda list.", "縁側一覧を変更できませんでした。"],
  publicHostKey: ["A host key cannot be saved for the public veranda.", "公開の縁側にはホスト鍵を保存できません。"],
  publicRename: ["The public veranda cannot be renamed.", "公開の縁側の名前は変更できません。"],
  publicForget: ["The public veranda cannot be removed from the list.", "公開の縁側は一覧から削除できません。"],
  required: ["Fill in this field.", "この項目を入力してください。"],
  numberRange: ["Enter a whole number from {0} to {1}.", "{0}〜{1}の整数を入力してください。"],
};

export const languageKey = 'engawa.language';
export function savedLanguage() {
  try { return localStorage.getItem(languageKey) === 'ja' ? 'ja' : 'en'; }
  catch { return 'en'; }
}
export function saveLanguage(language) { localStorage.setItem(languageKey, language); }
export let language = savedLanguage();

class Message {
  constructor(render) { this.render = render; }
  toString() { return this.render(language); }
}
const staticMessages = new Map();
export function msg(key, ...args) {
  const pair = copy[key];
  if (!args.length) {
    if (!staticMessages.has(key)) staticMessages.set(key, new Message(lang => pair[lang === 'ja' ? 1 : 0]));
    return staticMessages.get(key);
  }
  // Substitute only into UI-owned templates, never into user input or received text.
  return new Message(lang => pair[lang === 'ja' ? 1 : 0].replace(/\{(\d+)\}/g, (_, i) => String(args[i])));
}
export function parts(...values) { return new Message(() => values.filter(Boolean).join(' · ')); }

export class UiError extends Error {
  constructor(notice) { super(String(notice)); this.notice = notice; }
}
// WASM supplies its own localized diagnostics. Do not guess their meaning or translate arbitrary text.
export function diagnostic(error, fallback = msg('actionFailed')) {
  if (error instanceof UiError) return error.notice;
  const original = language, detail = error?.message || String(error);
  return new Message(lang => lang === original ? detail : String(fallback));
}

const bindings = new WeakMap();
function render(node, value) {
  const text = String(value);
  if (node.textContent !== text) node.textContent = text;
}
export function label(node, value) {
  if (value instanceof Message) {
    if (!bindings.has(node)) node.setAttribute('data-localized', '');
    bindings.set(node, value);
  } else if (bindings.delete(node)) {
    node.removeAttribute('data-localized');
  }
  render(node, value);
}

// Opt-in text and attributes only. Dynamic labels replace these bindings as views change.
const attributes = [];
export function initializeLabels() {
  for (const node of document.querySelectorAll('[data-ja]')) {
    const en = node.textContent;
    label(node, new Message(lang => lang === 'ja' ? node.dataset.ja : en));
  }
  for (const name of ['aria-label', 'placeholder', 'title']) {
    for (const node of document.querySelectorAll(`[data-ja-${name}]`)) {
      attributes.push([node, name, node.getAttribute(name), node.getAttribute(`data-ja-${name}`)]);
    }
  }
  renderLanguage(language);
}
export function renderLanguage(value) {
  language = value === 'ja' ? 'ja' : 'en';
  document.documentElement.lang = language;
  for (const node of document.querySelectorAll('[data-localized]')) render(node, bindings.get(node));
  for (const [node, name, en, ja] of attributes) node.setAttribute(name, language === 'ja' ? ja : en);
}
