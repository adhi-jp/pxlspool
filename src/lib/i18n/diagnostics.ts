import { en } from "./en";
import { ja } from "./ja";

const x11Timeout = "The X11 server did not respond in time";
const x11TimeoutJa = "X11 サーバーが時間内に応答しませんでした。";
const stderrReadError = "Could not read ffmpeg stderr";
const stderrReaderStopped = "The ffmpeg stderr reader thread terminated abnormally";
const x11TargetLabels = [
  ["Could not connect to X11", "X11 に接続できませんでした"],
  ["Could not query X11 extensions", "X11 の拡張機能を確認できませんでした"],
  ["Could not get the monitor list", "モニターの一覧を取得できませんでした"],
  ["Could not get the window list", "ウィンドウの一覧を取得できませんでした"],
] as const;

// Keys match messages returned by the Rust commands and recording status.
const exactMessages = new Map([
  ["Already recording", "すでに録画中です。"],
  ["Only X11 windows can be recorded on XWayland", "XWayland では X11 ウィンドウを録画できます。"],
  ["DISPLAY is not set. Start the app in an X11 session", "DISPLAY が設定されていません。X11 セッションでアプリを起動してください。"],
  [x11Timeout, x11TimeoutJa],
  ...x11TargetLabels.map(([prefix, label]) => [`${prefix}: ${x11Timeout}`, `${label}: ${x11TimeoutJa}`] as const),
  ["The selected X11 monitor is unavailable. Select a monitor again", "選択した X11 モニターを利用できません。モニターを選び直してください。"],
  ["The selected X11 window is unavailable. Refresh the window list and select again", "選択した X11 ウィンドウを利用できません。一覧を更新して選び直してください。"],
  ["Resize the two-pixel window before recording lossless video", "1×2 または 2×1 ピクセルのウィンドウは、サイズを変更してからロスレスで録画してください。"],
  ["Not recording", "録画中ではありません。"],
  ["Recording ended during startup", "開始処理中に録画が終了しました。"],
  ["Cannot restart while recording", "録画中は再起動できません。"],
  ["Could not start the new version: No update is ready", "更新の準備ができていないため、再起動できません。"],
  ["Could not start the new version: pxlspool is closing", "pxlspool の終了処理中は再起動できません。"],
  ["Cannot start recording because the app is closing", "アプリの終了処理中のため、録画を開始できません。"],
  ["The CLI disconnected before recording could start", "録画の開始前に CLI の接続が切れました。"],
  ["Select a recording target before using the hotkey", "ホットキーを使う前に録画対象を選択してください。"],
  ["Hotkey target update timed out", "ホットキーの対象の更新がタイムアウトしました。"],
  ["Recording did not start because the app did not respond in time. Press the hotkey again", "アプリの応答が遅れたため、録画を開始できませんでした。もう一度ホットキーを押してください。"],
  ["Could not confirm the hotkey target. Refresh the list and try again", "ホットキーの録画対象を確認できませんでした。一覧を更新して再試行してください。"],
  ["The region width and height must be even numbers of 2 or more", "録画範囲の幅と高さは、2 以上の偶数にしてください。"],
  ["The selected region is outside the screen. Select the region again", "選択した範囲が画面の外にあります。範囲を選び直してください。"],
  ["The screen resolution changed and the region no longer fits on the screen, so the recording ended", "画面の解像度が変わり、録画範囲が画面に収まらなくなったため、録画を終了しました。"],
  ["The system or the app was suspended, or the clock was changed", "システムかアプリが一時停止したか、時計が変更されたため、録画を終了しました。"],
  ["The system or the app was suspended", "システムかアプリが一時停止したため、録画を終了しました。"],
  ["The drive for the recording is almost full", "録画を保存するドライブの空き容量が残りわずかになったため、録画を終了しました。"],
  ["The video encoder stopped taking frames. The drive or the audio device may have stopped responding", "映像エンコーダーがフレームを受け取らなくなったため、録画を終了しました。ドライブまたは音声デバイスが応答しなくなった可能性があります。"],
  ["Cannot start lossless recording because the destination drive has less than 64 MB free", "保存先ドライブの空き容量が 64 MB 未満のため、ロスレス録画を開始できません。"],
  ["The window was moved off the screen, minimized, hidden or made smaller", "ウィンドウが画面の外に移動したか、最小化、非表示または縮小されたため、録画を終了しました。"],
  ["H.264 and HEVC recording needs Windows 11 24H2 or later. Choose Lossless instead", "H.264 と HEVC の録画には Windows 11 24H2 以降が必要です。代わりにロスレスを選んでください。"],
  ["The selected window has already been closed. Refresh the window list and select again", "選択したウィンドウはすでに閉じられています。一覧を更新して選び直してください。"],
  ["Could not get the selected monitor: Monitor not found. It may have been disconnected. Refresh the monitor list and select the monitor again", "選択したモニターが見つかりません。接続が解除された可能性があります。モニター一覧を更新して選び直してください。"],
  ["Could not find the main window", "メインウィンドウが見つかりませんでした。"],
  ["The region selection overlay is already open", "範囲選択ウィンドウはすでに開いています。"],
  ["Could not get the position of the selected monitor", "選択したモニターの位置を取得できませんでした。"],
  [en.hotkeyModifierRule, ja.hotkeyModifierRule],
  ["Could not register the hotkey: Another app already uses this key combination. Choose another one", "ホットキーを登録できませんでした: このキーの組み合わせは別のアプリが使用しています。別の組み合わせを選んでください。"],
  ["No hotkey is currently registered", "現在ホットキーは登録されていません。"],
  ["The system may keep this shortcut reserved until pxlspool restarts", "pxlspool を再起動するまで、このショートカットはシステムに予約されたままになる場合があります。"],
  ["The save folder must be an absolute path", "保存先フォルダーを絶対パスで指定してください。"],
  ["The frame rate must be 30 or 60", "フレームレートは 30 または 60 にしてください。"],
  ["The video bitrate must be from 500 to 200000 kbps", "映像ビットレートは 500～200000 kbps にしてください。"],
  ["No saved path to open was specified", "開く保存先が指定されていません。"],
  ["Could not create the save folder: Specify an absolute path", "保存先フォルダーを作成できませんでした。絶対パスを指定してください。"],
  ["Invalid save folder", "保存先フォルダーが無効です。"],
  ["Invalid output file name", "出力ファイル名が無効です。"],
  [String.raw`H.264/HEVC cannot save directly to the WSL side (\\wsl.localhost). Specify a path on a Windows drive or choose Lossless (--codec lossless)`, String.raw`H.264/HEVC では WSL 側（\\wsl.localhost）に直接保存できません。Windows ドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。`],
  ["The current H.264/HEVC encoder cannot save directly to a UNC path. Specify a path on a Windows drive or choose Lossless (--codec lossless)", "現在の H.264/HEVC エンコーダーでは UNC パスに直接保存できません。Windows ドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。"],
  ["The frame width and height must each be at least 2 pixels", "録画対象の幅と高さは、それぞれ 2 ピクセル以上必要です。"],
  ["Invalid BGRA frame dimensions", "BGRA フレームの寸法が無効です。"],
  ["The frame size is too large", "フレームのサイズが大きすぎます。"],
  ["Invalid BGRA frame row pitch or buffer length", "BGRA フレームの行ピッチまたはバッファー長が無効です。"],
  ["The encoder dimensions are not set", "エンコーダーに寸法が設定されていません。"],
  ["Failed to encode the frame: The encoder is not running", "エンコーダーが動作していないため、フレームをエンコードできませんでした。"],
  ["Failed to record: Could not receive any frames", "フレームを受信できなかったため、録画できませんでした。"],
  ["The input log requires XInput 2.1 or later", "入力ログには XInput 2.1 以降が必要です。"],
  ["Timed out starting input capture", "入力の取得を時間内に開始できませんでした。"],
  ["Timed out stopping the input log", "入力ログの記録が時間内に終了しませんでした。"],
  ["FFmpeg did not report the X11 start time", "FFmpeg から録画の開始時刻を取得できませんでした。"],
  ["The video keep-alive thread terminated abnormally", "映像の維持処理スレッドが異常終了しました。"],
  ["The audio capture thread terminated abnormally", "音声キャプチャースレッドが異常終了しました。"],
  ["The audio device does not respond", "音声デバイスが応答しません。"],
  ["System audio was interrupted while the output device changed", "出力デバイスの切り替え中にシステム音声が途切れました。"],
  ["The lossless video writer thread terminated abnormally", "ロスレス映像の書き込みスレッドが異常終了しました。"],
  ["Could not verify the original file", "録画時に作成したファイルかどうか確認できませんでした。"],
  ["FFmpeg left an empty file", "FFmpeg の出力ファイルが空です。"],
  ["Could not finalize the audio WAV", "音声の WAV ファイルを確定できませんでした。"],
  ["Could not verify the temporary WAV file. Some or all of the audio may be missing from the video", "一時 WAV ファイルを確認できませんでした。動画の音声が一部またはすべて欠けている可能性があります。"],
  ["The WAV length was inconsistent, so the live audio was kept", "WAV の長さが一致しなかったため、動画に記録済みの音声を残しました。"],
  ["Could not verify the live audio length. The WAV was kept to avoid replacing the audio with a shorter track", "動画に記録済みの音声の長さを確認できませんでした。短い音声で上書きしないよう、WAV ファイルを別に残しました。"],
  ["Only part of the WAV audio was muxed", "WAV の音声は一部だけが動画に保存されました。"],
  ["Could not open ffmpeg stderr", "ffmpeg の標準エラー出力を開けませんでした。"],
  [stderrReaderStopped, "ffmpeg の標準エラー出力を読み取るスレッドが異常終了しました。"],
  ["Could not open ffmpeg stdin", "ffmpeg の標準入力を開けませんでした。"],
  ["ffmpeg.exe not found. Place it in the same folder as the app", "ffmpeg.exe が見つかりません。アプリと同じフォルダーに配置してください。"],
  ["ffmpeg.exe not found. Place it in the same folder as the app or src-tauri/binaries/", "ffmpeg.exe が見つかりません。アプリと同じフォルダーか src-tauri/binaries/ に配置してください。"],
]);

// These prefixes introduce opaque OS, library, or path details.
const detailLabels = new Map([
  ["Error writing trailer", "ファイルの末尾情報を書き込めませんでした"],
  ["Error closing file", "ファイルを閉じられませんでした"],
  ["Error muxing a packet", "パケットを多重化できませんでした"],
  ["Could not create the settings folder", "設定フォルダーを作成できませんでした"],
  ["Could not convert the settings to JSON", "設定を JSON に変換できませんでした"],
  ["Could not save the settings", "設定を保存できませんでした"],
  ["Could not roll back the settings", "設定を元に戻せませんでした"],
  ["Invalid hotkey format", "ホットキーの形式が無効です"],
  ["Could not register the hotkey", "ホットキーを登録できませんでした"],
  ["Could not unregister the hotkey", "ホットキーの登録を解除できませんでした"],
  ...x11TargetLabels,
  ["Could not get the monitor index", "モニター番号を取得できませんでした"],
  ["Could not get the monitor name", "モニター名を取得できませんでした"],
  ["Could not get the monitor width", "モニターの幅を取得できませんでした"],
  ["Could not get the monitor height", "モニターの高さを取得できませんでした"],
  ["Could not get the selected monitor", "選択したモニターを取得できませんでした"],
  ["Could not get the primary monitor", "メインモニターを取得できませんでした"],
  ["Could not get the position of the selected monitor", "選択したモニターの位置を取得できませんでした"],
  ["Could not get the main window handle", "メインウィンドウのハンドルを取得できませんでした"],
  ["Could not get recording status", "録画状態を取得できませんでした"],
  ["Could not open the region selection", "範囲選択を開けませんでした"],
  ["Could not create the save folder", "保存先フォルダーを作成できませんでした"],
  ["Could not start the new version", "新しいバージョンを起動できませんでした"],
  ["Could not open the release page", "ダウンロードページを開けませんでした"],
  ["Could not open the save folder", "保存先フォルダーを開けませんでした"],
  ["Could not create the output file", "出力ファイルを作成できませんでした"],
  ["The output file already exists", "出力ファイルはすでに存在します"],
  ["Could not run FFmpeg. Install ffmpeg on PATH", "FFmpeg を実行できませんでした。ffmpeg をインストールして PATH に追加してください"],
  ["Timed out waiting for video", "時間内に映像を取得できませんでした"],
  ["Timed out stopping FFmpeg", "FFmpeg が時間内に終了しませんでした"],
  ["FFmpeg stopped adding video frames. The system clock may have been set back or the audio source may have stalled", "FFmpeg による映像の記録が止まりました。システムの時計が戻されたか、音声の入力元が停止した可能性があります"],
  ["The recording output is empty or has been replaced", "録画の出力ファイルが空か、置き換えられています"],
  ["Output reserved. Check the file and retry with another name", "出力ファイルを確保しました。ファイルを確認し、別のファイル名でやり直してください"],
  ["Could not start the video keep-alive thread", "映像の維持処理スレッドを開始できませんでした"],
  ["Failed to initialize the encoder. Try another codec. If the width or height is very small, try a larger area or Lossless", "エンコーダーを初期化できませんでした。別のコーデックをお試しください。幅や高さが極端に小さい場合は、録画範囲を広げるか、ロスレスを選んでください"],
  ["Failed to encode the frame", "フレームをエンコードできませんでした"],
  ["Failed to encode the video", "動画をエンコードできませんでした"],
  ["Failed to encode system audio", "システム音声をエンコードできませんでした"],
  ["Could not get the frame capture time", "フレームのキャプチャー時刻を取得できませんでした"],
  ["Could not read the frame back to the CPU", "フレームを CPU に読み戻せませんでした"],
  ["The capture thread exited with an error", "キャプチャースレッドがエラーで終了しました"],
  ["Failed to stop the capture", "キャプチャーを停止できませんでした"],
  ["Failed to finalize the MP4", "MP4 ファイルを確定できませんでした"],
  ["Could not create the temporary WAV file", "一時 WAV ファイルを作成できませんでした"],
  ["Could not write the WAV header", "WAV ヘッダーを書き込めませんでした"],
  ["Could not write PCM audio to the WAV file", "PCM 音声を WAV ファイルに書き込めませんでした"],
  ["Could not flush PCM audio to the WAV file", "残りの PCM 音声を WAV ファイルに書き込めませんでした"],
  ["Could not finalize the WAV header size", "WAV ヘッダーのサイズ情報を確定できませんでした"],
  ["Could not initialize the audio capture thread", "音声キャプチャースレッドを初期化できませんでした"],
  ["Failed to initialize COM for audio", "音声用の COM を初期化できませんでした"],
  ["Could not initialize the audio device list", "音声デバイスの一覧を初期化できませんでした"],
  ["Could not get the default audio output device", "既定の音声出力デバイスを取得できませんでした"],
  ["Could not create the audio capture client", "音声キャプチャークライアントを作成できませんでした"],
  ["Could not initialize loopback audio", "ループバック音声を初期化できませんでした"],
  ["Could not initialize the audio event", "音声イベントを初期化できませんでした"],
  ["Could not create the audio input client", "音声入力クライアントを作成できませんでした"],
  ["Could not start loopback audio", "ループバック音声を開始できませんでした"],
  ["Failed to capture system audio", "システム音声をキャプチャーできませんでした"],
  ["Failed to wait for the system audio event", "システム音声イベントの待機に失敗しました"],
  ["Could not start the lossless video writer thread", "ロスレス映像の書き込みスレッドを開始できませんでした"],
  ["Invalid frame dimensions", "フレームの寸法が無効です"],
  ["Could not start ffmpeg for lossless video", "ロスレス映像の処理に必要な ffmpeg を起動できませんでした"],
  ["Could not start the ffmpeg stderr reader thread", "ffmpeg の標準エラー出力を読み取るスレッドを開始できませんでした"],
  [stderrReadError, "ffmpeg の標準エラー出力を読み取れませんでした"],
  ["Could not send rawvideo to ffmpeg", "rawvideo を ffmpeg に送信できませんでした"],
  ["Could not start the audio FLAC mux", "FLAC 音声の多重化を開始できませんでした"],
]);

// These prefixes wrap another diagnostic from the app.
const wrapperLabels = new Map([
  ["Could not start the input log", "入力ログの記録を開始できませんでした"],
  ["Could not save the input log", "入力ログを保存できませんでした"],
  ["Could not move the finished recording to the output path", "録画ファイルを出力先に移動できませんでした"],
  ["The lossless video encode failed", "ロスレス映像のエンコードに失敗しました"],
  ["The audio FLAC mux failed", "FLAC 音声の多重化に失敗しました"],
  ["Could not start recording", "録画を開始できませんでした"],
  ["Failed to stop the audio capture", "音声キャプチャーを停止できませんでした"],
  ["Failed to finalize the PCM audio file", "PCM 音声ファイルを確定できませんでした"],
  ["FFmpeg failed. Check X11 capture, fd output and the selected codec", "FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください"],
  ["FFmpeg failed. Check X11 capture, fd output and the selected codec. For audio, check the PulseAudio playback monitor or turn off system audio (--audio off)", "FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください。音声については PulseAudio の再生モニターを確認してください。音声が不要な場合は「システム音声を録音」をオフにしてください（--audio off）"],
]);

const ffmpegOperations = new Map([
  ["audio FLAC mux", "FLAC 音声の多重化"],
  ["lossless video encode", "ロスレス映像のエンコード"],
]);

function ffmpegDetail(stderr: string): string {
  if (stderr === stderrReaderStopped || stderr.startsWith(`${stderrReadError}: `)) {
    return localizeMessage(stderr, false);
  }
  return stderr === "ffmpeg stderr is empty" ? "ffmpeg の標準エラー出力は空です。" : stderr;
}

function localizeMessage(message: string, unwrap = true): string {
  const exact = exactMessages.get(message) ?? detailLabels.get(message);
  if (exact !== undefined) return exact;

  const boundary = message.indexOf(": ");
  if (boundary >= 0) {
    const prefix = message.slice(0, boundary);
    // A target or clock failure can be followed by FFmpeg's output error.
    const cause = exactMessages.get(prefix);
    const detail = message.slice(boundary + 2);
    if (unwrap && cause && /^Error (?:writing trailer|closing file|muxing a packet)(?::|$)/.test(detail)) {
      return `${cause} ${localizeMessage(detail, false)}`;
    }
    const label = detailLabels.get(prefix);
    if (label !== undefined) return label + message.slice(boundary);
    const wrapper = unwrap ? wrapperLabels.get(prefix) : undefined;
    if (wrapper !== undefined) return `${wrapper}: ${localizeMessage(message.slice(boundary + 2), false)}`;
  }

  const size = /^The recording is expected to exceed 4 GiB \(about (\d+\.\d) GiB at the limit of (\d+) seconds\)\. Review --max-duration$/.exec(message);
  if (size) {
    return `録画ファイルが 4 GiB を超える見込みです（上限の ${size[2]} 秒で約 ${size[1]} GiB）。--max-duration を見直してください。`;
  }

  const lag = /^Lossless encoding could not keep up with the recording \((\d+\.\d) seconds behind at stop(?:, screen changes up to (\d+\.\d) seconds early)?(?:(, the app paused briefly)(, some screen changes before the pause may be missing)?)?(?:, and (?:the last (\d+\.\d) seconds were not saved|(less than 0\.1 seconds of video was lost at the end)))?\)\. Video and audio may be out of sync$/.exec(message);
  if (lag) {
    const [, behind, lead, paused, missing, seconds, shortTail] = lag;
    const early = lead ? `画面の変化が最大 ${lead} 秒早く記録されました。` : "";
    const pause = paused ? "アプリの動作が一時的に止まりました。" : "";
    const missed = missing ? "中断前の画面の変化が一部記録されなかった可能性があります。" : "";
    const tail = shortTail || seconds === "0.0"
      ? "末尾の 0.1 秒未満の映像は保存されませんでした。"
      : seconds ? `末尾の ${seconds} 秒は保存されませんでした。` : "";
    return `ロスレスエンコードが録画に追いつきませんでした（停止時点で ${behind} 秒の遅れ）。${early}${pause}${missed}${tail}映像と音声がずれている可能性があります。`;
  }

  const muxSpace = /^Not enough free space to combine the video with the WAV \(estimated need: (\d+\.\d) GB\)$/.exec(message);
  if (muxSpace) {
    return `空き容量が足りないため、動画に WAV の音声を結合できませんでした（必要な容量の目安: ${muxSpace[1]} GB）。`;
  }

  const network = /^The current H\.264\/HEVC encoder cannot save directly to a network save location \((.+)\)\. Specify a path on a local drive or choose Lossless \(--codec lossless\)$/.exec(message);
  if (network) {
    return `現在の H.264/HEVC エンコーダーではネットワーク上の保存先（${network[1]}）に直接保存できません。ローカルドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。`;
  }

  const extension = /^The output file extension must be (\.(?:mp4|mkv))$/.exec(message);
  if (extension) return `出力ファイルの拡張子は ${extension[1]} にしてください。`;

  const ffmpegFailure = /^The (audio FLAC mux|lossless video encode) failed \(([^\r\n]+?)\): ([\s\S]*)$/.exec(message);
  if (ffmpegFailure) {
    const operation = ffmpegOperations.get(ffmpegFailure[1]);
    return `${operation}に失敗しました (${ffmpegFailure[2]}): ${ffmpegDetail(ffmpegFailure[3])}`;
  }

  const timeout = /^The lossless video encode timed out, (so ffmpeg was terminated|and terminating ffmpeg also failed \(kill: [\s\S]*?\)): ([\s\S]*)$/.exec(message);
  if (timeout) {
    const outcome = timeout[1] === "so ffmpeg was terminated" ? "ffmpeg を終了しました" :
      "ffmpeg の終了にも失敗しました" + timeout[1].slice("and terminating ffmpeg also failed".length);
    return `ロスレス映像のエンコードがタイムアウトしたため、${outcome}: ${ffmpegDetail(timeout[2])}`;
  }

  const exitStatus = /^Could not get the exit status of the (audio FLAC mux|lossless video encode): (.*?): ([\s\S]*)$/.exec(message);
  if (exitStatus) {
    const operation = ffmpegOperations.get(exitStatus[1]);
    return `${operation}の終了ステータスを取得できませんでした: ${exitStatus[2]}: ${ffmpegDetail(exitStatus[3])}`;
  }

  return message;
}

type RecordingFailure = {
  causes: string;
  recovery?: { label: string; path: string };
  audio?: { label: string; path: string };
};

const recordingFailure = "Recording failed: ";
const videoSaved = "Video saved";
const outputReserved = "Output reserved. Check the file and retry with another name";

function parseRecordingFailure(message: string): RecordingFailure | null {
  if (!message.startsWith(recordingFailure)) return null;
  const details = message.slice(recordingFailure.length);

  // Rust joins causes with " / " and appends recovery paths after a named field.
  // The first field wins because a Linux path can contain any of these texts.
  const field = / \/ (Video saved|Temporary files kept|Check for temporary files|Output reserved\. Check the file and retry with another name): ((?:[a-zA-Z]:[\\/]|[\\/]{2}|\/)[\s\S]*)$/.exec(details);
  if (!field) return { causes: details };
  const causes = details.slice(0, field.index);
  const [, label, path] = field;
  if (label !== videoSaved) return { causes, recovery: { label, path } };

  // Videos end in .mp4 or .mkv, so only a real note ends with the WAV name.
  const audio = / \/ (Audio left as WAV|Check for a WAV file): ((?:[a-zA-Z]:[\\/]|[\\/]{2})[\s\S]*\.audio\.tmp\.wav)$/.exec(path);
  if (!audio) return { causes, recovery: { label, path } };
  return {
    causes,
    recovery: { label, path: path.slice(0, audio.index) },
    audio: { label: audio[1], path: audio[2] },
  };
}

export function hasRecordingRecovery(message: string): boolean {
  return parseRecordingFailure(message)?.recovery !== undefined;
}

// The path of a video that was saved although its recording reported an error.
export function savedVideoPath(message: string): string | null {
  const recovery = parseRecordingFailure(message)?.recovery;
  return recovery?.label === videoSaved ? recovery.path : null;
}

function localizeRecordingFailure({ causes, recovery, audio }: RecordingFailure): string {
  // Linux supplies one cause for a reserved output. Its FFmpeg detail can contain " / ".
  const parts = recovery?.label === outputReserved && recovery.path.startsWith("/") ? [causes] : causes.split(" / ");
  const failure = "録画に失敗しました: " + parts.map((part) => localizeMessage(part)).join(" / ");
  if (!recovery) return failure;
  if (recovery.label === outputReserved) return `${failure} / ${localizeMessage(`${outputReserved}: ${recovery.path}`)}`;
  if (recovery.label === "Temporary files kept") return `${failure} / 一時ファイルの保存先: ${recovery.path}`;
  if (recovery.label === "Check for temporary files") return `${failure} / 一時ファイルの有無を確認してください: ${recovery.path}`;
  if (!audio) return `${failure} / 動画の保存先: ${recovery.path}`;
  const label = audio.label === "Audio left as WAV" ? "音声の WAV ファイル" : "WAV ファイルの有無を確認してください";
  return `${failure} / 動画の保存先: ${recovery.path} / ${label}: ${audio.path}`;
}

// Hotkey operations can append registration and rollback failures to the primary error.
const hotkeyContinuations = / \/ (?=Could not (?:unregister the hotkey|register the hotkey|roll back the settings): |No hotkey is currently registered$|The system may keep this shortcut reserved until pxlspool restarts$)/;
const hotkeyFailure = /^(?:Invalid hotkey format: |Could not (?:register the hotkey|unregister the hotkey|save the settings|create the settings folder|convert the settings to JSON): )/;

export function localizeDiagnostic(message: string, locale: "en" | "ja"): string {
  if (locale === "en" || message === "") return message;
  const failure = parseRecordingFailure(message);
  if (failure) return localizeRecordingFailure(failure);
  if (message.startsWith(en.hotkeyModifierRule) || hotkeyFailure.test(message)) {
    return message.split(hotkeyContinuations).map((part) => localizeMessage(part)).join(" / ");
  }
  return localizeMessage(message);
}
