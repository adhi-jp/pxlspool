import audio from "../../src-tauri/src/audio.rs?raw";
import disk from "../../src-tauri/src/disk.rs?raw";
import keeper from "../../src-tauri/src/ffmpeg_keeper.rs?raw";
import hotkey from "../../src-tauri/src/hotkey.rs?raw";
import inputLog from "../../src-tauri/src/input_log.rs?raw";
import inputLogLinux from "../../src-tauri/src/input_log/linux.rs?raw";
import lossless from "../../src-tauri/src/lossless.rs?raw";
import recording from "../../src-tauri/src/recording.rs?raw";
import linux from "../../src-tauri/src/recording/linux.rs?raw";
import region from "../../src-tauri/src/region.rs?raw";
import settings from "../../src-tauri/src/settings.rs?raw";
import update from "../../src-tauri/src/update.rs?raw";
import x11 from "../../src-tauri/src/x11.rs?raw";
import x11Stream from "../../src-tauri/src/x11/stream.rs?raw";
import { localizeDiagnostic, savedVideoPath } from "../../src/lib/i18n/diagnostics.ts";

/** @param {(condition: boolean, message: string) => void} assert */
export function checkDiagnostics(assert) {
  // Bind fixtures to the Rust format strings so a producer edit cannot silently lose a translation.
  /** @param {string} source @param {string} template @param {...string} fields */
  function fromRust(source, template, ...fields) {
    const production = source.split("\n#[cfg(test)]", 1)[0];
    assert(production.includes(`"${template}"`), `Rust no longer emits: ${template}`);
    let field = 0;
    const message = template.replace(/\{[^{}]*\}/g, () => fields[field++]);
    assert(field === fields.length, `Incorrect diagnostic fixture fields: ${template}`);
    return message;
  }

  const errorDetail = String.raw`device error (0x80070005): C:\保存先\Could not save the settings`;
  const x11Timeout = fromRust(x11Stream, "The X11 server did not respond in time");
  const x11TimeoutJa = "X11 サーバーが時間内に応答しませんでした。";
  const failedSave = fromRust(settings, "Could not save the settings: {error}", errorDetail);
  const hotkeyInUse = fromRust(hotkey, "Could not register the hotkey: Another app already uses this key combination. Choose another one");
  const register = fromRust(hotkey, "Could not register the hotkey: {error}", "Ctrl+Shift+F9");
  const unregister = fromRust(hotkey, "Could not unregister the hotkey: {error}", "Ctrl+Alt+R");
  const hotkeyRecovery = fromRust(
    hotkey, "{error} / {rollback} / No hotkey is currently registered", unregister, register,
  );
  const failedEnableRollback = fromRust(
    hotkey, "{error} / {rollback} / The system may keep this shortcut reserved until pxlspool restarts",
    failedSave, unregister,
  );
  const warning = fromRust(
    recording,
    "The recording is expected to exceed 4 GiB (about {gibibytes:.1} GiB at the limit of {max_duration_secs} seconds). Review --max-duration",
    "5.2", "3600",
  );
  const lagTail = fromRust(lossless, ", and the last {seconds} seconds were not saved", "1.1");
  const shortTail = fromRust(lossless, ", and less than 0.1 seconds of video was lost at the end");
  const lagEarly = fromRust(lossless, ", screen changes up to {:.1} seconds early", "3.4");
  const lagPause = fromRust(lossless, ", the app paused briefly");
  const lagMissing = fromRust(lossless, ", some screen changes before the pause may be missing");
  /** @param {string} early @param {string} tail @param {string} [pause] @param {string} [missing] */
  const lag = (early, tail, pause = "", missing = "") => fromRust(
    lossless,
    "Lossless encoding could not keep up with the recording ({:.1} seconds behind at stop{early_note}{pause}{missing}{tail}). Video and audio may be out of sync",
    "2.3", early, pause, missing, tail,
  );
  const lagCases = [];
  const pauseJa = "アプリの動作が一時的に止まりました。";
  const shortTailJa = "末尾の 0.1 秒未満の映像は保存されませんでした。";
  for (const [early, earlyJa] of [["", ""], [lagEarly, "画面の変化が最大 3.4 秒早く記録されました。"]]) {
    for (const [pause, missing, detailJa] of [
      ["", "", ""],
      [lagPause, "", pauseJa],
      [lagPause, lagMissing, pauseJa + "中断前の画面の変化が一部記録されなかった可能性があります。"],
    ]) {
      for (const [tail, tailJa] of [
        ["", ""], [lagTail, "末尾の 1.1 秒は保存されませんでした。"], [shortTail, shortTailJa],
        [lagTail.replace("1.1", "0.0"), shortTailJa], // Older versions rounded short tails down to zero.
      ]) {
        lagCases.push([
          lag(early, tail, pause, missing),
          `ロスレスエンコードが録画に追いつきませんでした（停止時点で 2.3 秒の遅れ）。${earlyJa}${detailJa}${tailJa}映像と音声がずれている可能性があります。`,
        ]);
      }
    }
  }
  const video = String.raw`\\server\共有\録画.mkv`;
  const earlyStop = fromRust(recording, "Recording failed: Recording ended during startup / Video saved: {path}", video);
  assert(savedVideoPath(earlyStop) === video && localizeDiagnostic(earlyStop, "ja") ===
    `録画に失敗しました: 開始処理中に録画が終了しました。 / 動画の保存先: ${video}`, "Startup recovery path missing");
  const wav = video + ".audio.tmp.wav";
  const videoTemp = video + ".video.tmp.mkv";
  const temporary = fromRust(lossless, "{} / {}", videoTemp, wav);
  const wavNote = fromRust(recording, " / Audio left as WAV: {wav_path}", wav);
  const unknownWav = fromRust(recording, " / Check for a WAV file: {wav_path}", wav);
  const unverified = fromRust(recording, "Could not verify the temporary WAV file. Some or all of the audio may be missing from the video");
  const checkWav = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", `${errorDetail} / ${unverified}`, video, unknownWav);
  const wavOnlyFailure = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", unverified, video, unknownWav);
  assert(savedVideoPath(wavOnlyFailure) === video, "Unverified WAV obscured the saved video path");
  const temporaryFailure = fromRust(recording, "Recording failed: {} / Temporary files kept: {paths}", errorDetail, temporary);
  const possibleTemps = fromRust(recording, "Recording failed: {} / Check for temporary files: {}", errorDetail, temporary);
  const partialAudio = fromRust(lossless, "Only part of the WAV audio was muxed");
  const write = fromRust(audio, "Could not write PCM audio to the WAV file: {write_error}", errorDetail);
  const header = fromRust(audio, "Could not finalize the WAV header size: {error}", errorDetail);
  const patch = fromRust(recording, "Failed to finalize the PCM audio file: {error}", header);
  const failedWav = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", `${write} / ${patch}`, video, wavNote);
  const flush = fromRust(audio, "Could not flush PCM audio to the WAV file: {error}", errorDetail);
  const finalize = fromRust(recording, "Failed to finalize the PCM audio file: {error}", flush);
  const keptAudio = fromRust(lossless, "The WAV length was inconsistent, so the live audio was kept");
  const uncertain = fromRust(lossless, "Could not verify the live audio length. The WAV was kept to avoid replacing the audio with a shorter track");
  const keptBoth = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", uncertain, video, wavNote);
  const recovered = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", `${finalize} / ${keptAudio}`, video, wavNote);
  const saved = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", lag("", lagTail), video, wavNote);
  const muxSpace = fromRust(lossless, "Not enough free space to combine the video with the WAV (estimated need: {:.1} GB)", "7.5");
  const savedWithoutMux = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", muxSpace, video, wavNote);
  const ffmpegDetail = `${errorDetail}\n[flac] unsupported / additional information`;
  const losslessFailure = fromRust(lossless, "The audio FLAC mux failed ({}): {}", "exit code: 1", ffmpegDetail);
  const incompleteMux = fromRust(lossless, "The audio FLAC mux failed: {detail}", ffmpegDetail);
  const savedAfterMuxError = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", incompleteMux, video, wavNote);
  const stderrReadError = fromRust(lossless, "Could not read ffmpeg stderr: {error}", errorDetail);
  const stderrReaderStopped = fromRust(lossless, "The ffmpeg stderr reader thread terminated abnormally");
  const empty = fromRust(lossless, "ffmpeg stderr is empty");
  const failedEncode = fromRust(lossless, "The lossless video encode failed ({}): {}", "exit code: 1", empty);
  const timedOut = fromRust(lossless, "The {operation} timed out, so ffmpeg was terminated: {}", "lossless video encode", empty);
  const noStatus = fromRust(lossless, "Could not get the exit status of the {operation}: {error}: {}", "audio FLAC mux", "os error 5", empty);
  const unc = "//server/share/録画.mkv";
  const uncNote = fromRust(recording, " / Audio left as WAV: {wav_path}", unc + ".audio.tmp.wav");
  const uncSaved = fromRust(recording, "Recording failed: {} / Video saved: {path}{wav_note}", errorDetail, unc, uncNote);
  const lostRegion = fromRust(recording, "The screen resolution changed and the region no longer fits on the screen, so the recording ended");
  const regionSaved = fromRust(recording, "Recording failed: {} / Video saved: {saved_path}", lostRegion, video);
  const missingAudio = fromRust(audio, "Could not get the default audio output device: {error}", errorDetail);
  const wrapped = fromRust(recording, "Could not start recording: {audio_error}", missingAudio);
  const badMp4 = fromRust(recording, "Failed to finalize the MP4: {cause}", errorDetail);
  const incompleteMp4 = fromRust(recording,
    "Recording failed: {} / Output reserved. Check the file and retry with another name: {saved_path}",
    badMp4, video);
  const setupFailure = fromRust(recording, "Recording failed: {cause} / {detail}", wrapped, incompleteMp4.slice("Recording failed: ".length));

  const stall = fromRust(linux, "FFmpeg stopped adding video frames. The system clock may have been set back or the audio source may have stalled");
  const clockJump = fromRust(linux, "The system or the app was suspended, or the clock was changed");
  const linuxFailure = (detail) =>
    fromRust(linux, "FFmpeg failed. Check X11 capture, fd output and the selected codec: {detail}", detail);

  // Linux allows a file name that looks like the WAV note.
  const wavLikePath = "//home/user/a / Audio left as WAV: //b/録画.mp4";
  const linuxPath = "/home/user/ビデオ / Could not create the output file: 録画.mp4";
  const logCause = fromRust(recording, "Could not save the input log: {detail}", errorDetail);
  const logFailure = fromRust(recording, "Recording failed: {cause} / Video saved: {path}", logCause, linuxPath);
  const translated = localizeDiagnostic(logFailure, "ja");
  assert(!translated.includes("Could not save the input log") && !translated.includes("Video saved") &&
    translated.includes(errorDetail) && translated.endsWith(linuxPath), "Input log translation lost detail or path");
  assert(localizeDiagnostic(logFailure, "en") === logFailure, "English input log failure changed");
  const launchDetail = `${errorDetail} / ${badMp4}`;
  // The keeper process names the reason and the app appends the detail.
  const startFfmpegError = `${fromRust(keeper, "Could not run FFmpeg. Install ffmpeg on PATH")}: ${launchDetail}`;
  const linuxRecordingFailure = fromRust(linux, "Recording failed: {detail} / Output reserved. Check the file and retry with another name: {path}", startFfmpegError, linuxPath);
  const linuxAudioError = fromRust(
    linux,
    "FFmpeg failed. Check X11 capture, fd output and the selected codec. For audio, check the PulseAudio playback monitor or turn off system audio (--audio off): {detail}",
    ffmpegDetail,
  );
  const wslError = fromRust(recording, String.raw`H.264/HEVC cannot save directly to the WSL side (\\wsl.localhost). Specify a path on a Windows drive or choose Lossless (--codec lossless)`);
  const uncError = fromRust(recording, "The current H.264/HEVC encoder cannot save directly to a UNC path. Specify a path on a Windows drive or choose Lossless (--codec lossless)");
  const networkError = fromRust(recording, "The current H.264/HEVC encoder cannot save directly to a network save location ({network_path}). Specify a path on a local drive or choose Lossless (--codec lossless)", "Z:\\録画");
  const earlyEnds = [
    [fromRust(audio, "The system or the app was suspended"), "システムかアプリが一時停止したため、録画を終了しました。"],
    [fromRust(disk, "The drive for the recording is almost full"), "録画を保存するドライブの空き容量が残りわずかになったため、録画を終了しました。"],
    [fromRust(lossless, "The video encoder stopped taking frames. The drive or the audio device may have stopped responding"), "映像エンコーダーがフレームを受け取らなくなったため、録画を終了しました。ドライブまたは音声デバイスが応答しなくなった可能性があります。"],
    [fromRust(linux, "The window was moved off the screen, minimized, hidden or made smaller"), "ウィンドウが画面の外に移動したか、最小化、非表示または縮小されたため、録画を終了しました。"],
  ];
  const startLog = (cause) => fromRust(inputLog, "Could not start the input log: {error}", cause);
  const saveLog = (cause) => fromRust(recording, "Could not save the input log: {detail}", cause);
  const videoTimeout = fromRust(linux, "Timed out waiting for video");
  const oldWindows = fromRust(recording, "H.264 and HEVC recording needs Windows 11 24H2 or later. Choose Lossless instead");
  const oldWindowsJa = "H.264 と HEVC の録画には Windows 11 24H2 以降が必要です。代わりにロスレスを選んでください。";
  const encoder = fromRust(
    recording,
    "Failed to initialize the encoder. Try another codec. If the width or height is very small, try a larger area or Lossless: {width}x{height}: {error}",
    "2", "16", errorDetail,
  );

  for (const [message, expected] of [
    [fromRust(settings, "The save folder must be an absolute path"), "保存先フォルダーを絶対パスで指定してください。"],
    [fromRust(settings, "The video bitrate must be from 500 to 200000 kbps"), "映像ビットレートは 500～200000 kbps にしてください。"],
    [fromRust(recording, "The frame width and height must each be at least 2 pixels"), "録画対象の幅と高さは、それぞれ 2 ピクセル以上必要です。"],
    [fromRust(recording, "Already recording"), "すでに録画中です。"],
    [fromRust(recording, "The selected window has already been closed. Refresh the window list and select again"), "選択したウィンドウはすでに閉じられています。一覧を更新して選び直してください。"],
    [fromRust(recording, "Could not get the selected monitor: Monitor not found. It may have been disconnected. Refresh the monitor list and select the monitor again"), "選択したモニターが見つかりません。接続が解除された可能性があります。モニター一覧を更新して選び直してください。"],
    [fromRust(region, "Could not open the region selection: {error}", errorDetail), `範囲選択を開けませんでした: ${errorDetail}`],
    [fromRust(x11, "Only X11 windows can be recorded on XWayland"), "XWayland では X11 ウィンドウを録画できます。"],
    [fromRust(linux, "Resize the two-pixel window before recording lossless video"), "1×2 または 2×1 ピクセルのウィンドウは、サイズを変更してからロスレスで録画してください。"],
    [fromRust(recording, "Select a recording target before using the hotkey"), "ホットキーを使う前に録画対象を選択してください。"],
    [fromRust(recording, "Could not confirm the hotkey target. Refresh the list and try again"), "ホットキーの録画対象を確認できませんでした。一覧を更新して再試行してください。"],
    [fromRust(recording, "Recording did not start because the app did not respond in time. Press the hotkey again"), "アプリの応答が遅れたため、録画を開始できませんでした。もう一度ホットキーを押してください。"],
    [fromRust(x11, "The selected X11 window is unavailable. Refresh the window list and select again"), "選択した X11 ウィンドウを利用できません。一覧を更新して選び直してください。"],
    [fromRust(x11, "Could not connect to X11: {error}", errorDetail), `X11 に接続できませんでした: ${errorDetail}`],
    [x11Timeout, x11TimeoutJa],
    [fromRust(x11, "Could not connect to X11: {error}", x11Timeout), `X11 に接続できませんでした: ${x11TimeoutJa}`],
    [fromRust(x11, "Could not query X11 extensions: {error}", x11Timeout), `X11 の拡張機能を確認できませんでした: ${x11TimeoutJa}`],
    [fromRust(x11, "Could not get the monitor list: {error}", x11Timeout), `モニターの一覧を取得できませんでした: ${x11TimeoutJa}`],
    [fromRust(x11, "Could not get the window list: {TIMEOUT}", x11Timeout), `ウィンドウの一覧を取得できませんでした: ${x11TimeoutJa}`],
    [fromRust(x11, "Could not get the window list: {error}", `Connection reset by peer (os error 104): ${x11Timeout}`),
      `ウィンドウの一覧を取得できませんでした: Connection reset by peer (os error 104): ${x11Timeout}`],
    [linuxRecordingFailure, `録画に失敗しました: FFmpeg を実行できませんでした。ffmpeg をインストールして PATH に追加してください: ${launchDetail} / 出力ファイルを確保しました。ファイルを確認し、別のファイル名でやり直してください: ${linuxPath}`],
    [clockJump, "システムかアプリが一時停止したか、時計が変更されたため、録画を終了しました。"],
    [fromRust(linux, "Recording failed: {detail} / Video saved: {path}", `${clockJump}: Error closing file: File too large`, linuxPath),
      `録画に失敗しました: システムかアプリが一時停止したか、時計が変更されたため、録画を終了しました。 ファイルを閉じられませんでした: File too large / 動画の保存先: ${linuxPath}`],
    [fromRust(linux, "Recording failed: {detail} / Video saved: {path}", clockJump, linuxPath), `録画に失敗しました: システムかアプリが一時停止したか、時計が変更されたため、録画を終了しました。 / 動画の保存先: ${linuxPath}`],
    [linuxFailure(stall), "FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください: FFmpeg による映像の記録が止まりました。システムの時計が戻されたか、音声の入力元が停止した可能性があります"],
    [linuxFailure(`${stall}: ${ffmpegDetail}`), `FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください: FFmpeg による映像の記録が止まりました。システムの時計が戻されたか、音声の入力元が停止した可能性があります: ${ffmpegDetail}`],
    [linuxFailure(videoTimeout), "FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください: 時間内に映像を取得できませんでした"],
    [linuxFailure(`${videoTimeout}: ${ffmpegDetail}`), `FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください: 時間内に映像を取得できませんでした: ${ffmpegDetail}`],
    [linuxFailure(fromRust(linux, "Timed out stopping FFmpeg")), "FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください: FFmpeg が時間内に終了しませんでした"],
    [startLog(fromRust(inputLogLinux, "The input log requires XInput 2.1 or later")), "入力ログの記録を開始できませんでした: 入力ログには XInput 2.1 以降が必要です。"],
    [startLog(fromRust(inputLog, "Timed out starting input capture")), "入力ログの記録を開始できませんでした: 入力の取得を時間内に開始できませんでした。"],
    [startLog(errorDetail), `入力ログの記録を開始できませんでした: ${errorDetail}`],
    [`Recording failed: ${saveLog(fromRust(inputLog, "Timed out stopping the input log"))} / Video saved: ${video}`,
      `録画に失敗しました: 入力ログを保存できませんでした: 入力ログの記録が時間内に終了しませんでした。 / 動画の保存先: ${video}`],
    [saveLog(fromRust(linux, "FFmpeg did not report the X11 start time")), "入力ログを保存できませんでした: FFmpeg から録画の開始時刻を取得できませんでした。"],
    [linuxAudioError, `FFmpeg が失敗しました。X11 キャプチャー、fd 出力、選択したコーデックを確認してください。音声については PulseAudio の再生モニターを確認してください。音声が不要な場合は「システム音声を録音」をオフにしてください（--audio off）: ${ffmpegDetail}`],
    [wslError, String.raw`H.264/HEVC では WSL 側（\\wsl.localhost）に直接保存できません。Windows ドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。`],
    [uncError, "現在の H.264/HEVC エンコーダーでは UNC パスに直接保存できません。Windows ドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。"],
    [networkError, "現在の H.264/HEVC エンコーダーではネットワーク上の保存先（Z:\\録画）に直接保存できません。ローカルドライブ上のパスを指定するか、ロスレス（--codec lossless）を選んでください。"],
    ...earlyEnds.flatMap(([cause, translation]) => [
      [cause, translation],
      [`Recording failed: ${cause} / Video saved: ${video}`, `録画に失敗しました: ${translation} / 動画の保存先: ${video}`],
    ]),
    [fromRust(update, "Cannot restart while recording"), "録画中は再起動できません。"],
    [fromRust(update, "Could not start the new version: {detail}", errorDetail), `新しいバージョンを起動できませんでした: ${errorDetail}`],
    [fromRust(update, "Could not start the new version: {detail}", fromRust(update, "No update is ready")), "更新の準備ができていないため、再起動できません。"],
    [fromRust(update, "Could not start the new version: {detail}", fromRust(update, "pxlspool is closing")), "pxlspool の終了処理中は再起動できません。"],
    [fromRust(update, "Could not open the release page: {error}", errorDetail), `ダウンロードページを開けませんでした: ${errorDetail}`],
    [oldWindows, oldWindowsJa],
    [fromRust(recording, "Recording failed: {}", encoder),
      `録画に失敗しました: エンコーダーを初期化できませんでした。別のコーデックをお試しください。幅や高さが極端に小さい場合は、録画範囲を広げるか、ロスレスを選んでください: 2x16: ${errorDetail}`],
    [fromRust(recording, "Cannot start lossless recording because the destination drive has less than 64 MB free"),
      "保存先ドライブの空き容量が 64 MB 未満のため、ロスレス録画を開始できません。"],
    [fromRust(recording, "The CLI disconnected before recording could start"), "録画の開始前に CLI の接続が切れました。"],
    [`Could not start recording: ${oldWindows}`, `録画を開始できませんでした: ${oldWindowsJa}`],
    [failedSave, `設定を保存できませんでした: ${errorDetail}`],
    [fromRust(hotkey, "Use Ctrl, Alt, Shift, or Win with this key"), "このキーは Ctrl、Alt、Shift、Win のいずれかと一緒に押してください"],
    [hotkeyInUse, "ホットキーを登録できませんでした: このキーの組み合わせは別のアプリが使用しています。別の組み合わせを選んでください。"],
    [`${hotkeyInUse} / ${register} / No hotkey is currently registered`, "ホットキーを登録できませんでした: このキーの組み合わせは別のアプリが使用しています。別の組み合わせを選んでください。 / ホットキーを登録できませんでした: Ctrl+Shift+F9 / 現在ホットキーは登録されていません。"],
    [hotkeyRecovery, "ホットキーの登録を解除できませんでした: Ctrl+Alt+R / ホットキーを登録できませんでした: Ctrl+Shift+F9 / 現在ホットキーは登録されていません。"],
    [failedEnableRollback, `設定を保存できませんでした: ${errorDetail} / ホットキーの登録を解除できませんでした: Ctrl+Alt+R / pxlspool を再起動するまで、このショートカットはシステムに予約されたままになる場合があります。`],
    [warning, "録画ファイルが 4 GiB を超える見込みです（上限の 3600 秒で約 5.2 GiB）。--max-duration を見直してください。"],
    ...lagCases,
    [saved, `録画に失敗しました: ロスレスエンコードが録画に追いつきませんでした（停止時点で 2.3 秒の遅れ）。末尾の 1.1 秒は保存されませんでした。映像と音声がずれている可能性があります。 / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [regionSaved, `録画に失敗しました: 画面の解像度が変わり、録画範囲が画面に収まらなくなったため、録画を終了しました。 / 動画の保存先: ${video}`],
    [temporaryFailure, `録画に失敗しました: ${errorDetail} / 一時ファイルの保存先: ${temporary}`],
    [possibleTemps, `録画に失敗しました: ${errorDetail} / 一時ファイルの有無を確認してください: ${temporary}`],
    [partialAudio, "WAV の音声は一部だけが動画に保存されました。"],
    [failedWav, `録画に失敗しました: PCM 音声を WAV ファイルに書き込めませんでした: ${errorDetail} / PCM 音声ファイルを確定できませんでした: WAV ヘッダーのサイズ情報を確定できませんでした: ${errorDetail} / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [fromRust(lossless, "Could not finalize the audio WAV"), "音声の WAV ファイルを確定できませんでした。"],
    [keptBoth, `録画に失敗しました: 動画に記録済みの音声の長さを確認できませんでした。短い音声で上書きしないよう、WAV ファイルを別に残しました。 / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [recovered, `録画に失敗しました: PCM 音声ファイルを確定できませんでした: 残りの PCM 音声を WAV ファイルに書き込めませんでした: ${errorDetail} / WAV の長さが一致しなかったため、動画に記録済みの音声を残しました。 / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [uncSaved, `録画に失敗しました: ${errorDetail} / 動画の保存先: ${unc} / 音声の WAV ファイル: ${unc}.audio.tmp.wav`],
    [checkWav, `録画に失敗しました: ${errorDetail} / 一時 WAV ファイルを確認できませんでした。動画の音声が一部またはすべて欠けている可能性があります。 / 動画の保存先: ${video} / WAV ファイルの有無を確認してください: ${wav}`],
    [wavOnlyFailure, `録画に失敗しました: 一時 WAV ファイルを確認できませんでした。動画の音声が一部またはすべて欠けている可能性があります。 / 動画の保存先: ${video} / WAV ファイルの有無を確認してください: ${wav}`],
    [`Recording failed: ${errorDetail} / Video saved: ${wavLikePath}`, `録画に失敗しました: ${errorDetail} / 動画の保存先: ${wavLikePath}`],
    [savedWithoutMux, `録画に失敗しました: 空き容量が足りないため、動画に WAV の音声を結合できませんでした（必要な容量の目安: 7.5 GB）。 / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [losslessFailure, `FLAC 音声の多重化に失敗しました (exit code: 1): ${ffmpegDetail}`],
    [savedAfterMuxError, `録画に失敗しました: FLAC 音声の多重化に失敗しました: ${ffmpegDetail} / 動画の保存先: ${video} / 音声の WAV ファイル: ${wav}`],
    [fromRust(lossless, "The audio FLAC mux failed: {detail}", stderrReadError),
      `FLAC 音声の多重化に失敗しました: ffmpeg の標準エラー出力を読み取れませんでした: ${errorDetail}`],
    [fromRust(lossless, "The audio FLAC mux failed: {detail}", stderrReaderStopped),
      "FLAC 音声の多重化に失敗しました: ffmpeg の標準エラー出力を読み取るスレッドが異常終了しました。"],
    [fromRust(lossless, "The audio FLAC mux failed ({}): {}", "exit code: 1", stderrReadError),
      `FLAC 音声の多重化に失敗しました (exit code: 1): ffmpeg の標準エラー出力を読み取れませんでした: ${errorDetail}`],
    [fromRust(lossless, "The {operation} timed out, so ffmpeg was terminated: {}", "lossless video encode", stderrReaderStopped),
      "ロスレス映像のエンコードがタイムアウトしたため、ffmpeg を終了しました: ffmpeg の標準エラー出力を読み取るスレッドが異常終了しました。"],
    [fromRust(lossless, "The audio FLAC mux failed: {error}", fromRust(lossless, "FFmpeg left an empty file")),
      "FLAC 音声の多重化に失敗しました: FFmpeg の出力ファイルが空です。"],
    [fromRust(lossless, "The lossless video encode failed: {error}", fromRust(lossless, "FFmpeg left an empty file")),
      "ロスレス映像のエンコードに失敗しました: FFmpeg の出力ファイルが空です。"],
    [fromRust(lossless, "Could not move the finished recording to the output path: {error}", fromRust(lossless, "Could not verify the original file")),
      "録画ファイルを出力先に移動できませんでした: 録画時に作成したファイルかどうか確認できませんでした。"],
    [failedEncode, "ロスレス映像のエンコードに失敗しました (exit code: 1): ffmpeg の標準エラー出力は空です。"],
    [timedOut, "ロスレス映像のエンコードがタイムアウトしたため、ffmpeg を終了しました: ffmpeg の標準エラー出力は空です。"],
    [noStatus, "FLAC 音声の多重化の終了ステータスを取得できませんでした: os error 5: ffmpeg の標準エラー出力は空です。"],
    [empty, empty],
    [fromRust(audio, "System audio was interrupted while the output device changed"), "出力デバイスの切り替え中にシステム音声が途切れました。"],
    [fromRust(recording, "Failed to stop the audio capture: {error}", fromRust(audio, "The audio device does not respond")),
      "音声キャプチャーを停止できませんでした: 音声デバイスが応答しません。"],
    [wrapped, `録画を開始できませんでした: 既定の音声出力デバイスを取得できませんでした: ${errorDetail}`],
    [setupFailure, `録画に失敗しました: 録画を開始できませんでした: 既定の音声出力デバイスを取得できませんでした: ${errorDetail} / MP4 ファイルを確定できませんでした: ${errorDetail} / 出力ファイルを確保しました。ファイルを確認し、別のファイル名でやり直してください: ${video}`],
    ["", ""],
    [`Unknown diagnostic / ${failedSave}`, `Unknown diagnostic / ${failedSave}`],
    ["toString", "toString"],
  ]) {
    assert(localizeDiagnostic(message, "ja") === expected, `Incorrect Japanese display: ${message}`);
    assert(localizeDiagnostic(message, "en") === message, `English diagnostic changed: ${message}`);
  }
}

/** @param {(condition: boolean, message: string) => void} assert */
export function checkSavedVideoPaths(assert) {
  const cause = "Lossless encoding could not keep up / Failed to capture system audio: 0x88890004";
  const windowsPaths = ["C:\\Videos\\録画.mkv", "D:/a / b/out.mkv", "\\\\server\\share\\out.mkv", "//server/share/out.mkv"];
  const linuxPaths = [
    "/home/user/out.mp4", "/a / b/out.mkv", "//a / Audio left as WAV: //b/out.mkv",
    "/a / Video saved: /b.mp4", "/a / Temporary files kept: /b.mp4",
  ];
  for (const path of [...windowsPaths, ...linuxPaths]) {
    const message = `Recording failed: ${cause} / Video saved: ${path}`;
    assert(savedVideoPath(message) === path, `Wrong path from: ${message}`);
  }
  for (const path of windowsPaths) {
    for (const note of ["Audio left as WAV", "Check for a WAV file"]) {
      const message = `Recording failed: ${cause} / Video saved: ${path} / ${note}: ${path}.audio.tmp.wav`;
      assert(savedVideoPath(message) === path, `Wrong path from: ${message}`);
    }
  }
  for (const message of [
    "", cause, "Already recording",
    "Recording failed: Device removed",
    "Recording failed: Device removed / Temporary files kept: C:\\out.mkv.video.tmp.mkv / C:\\out.mkv.audio.tmp.wav",
    "Recording failed: Device removed / Check for temporary files: C:\\out.mkv.video.tmp.mkv",
    "Recording failed: Failed / Output reserved. Check the file and retry with another name: /a / Video saved: /b.mp4",
  ]) assert(savedVideoPath(message) === null, `Unexpected path from: ${message}`);
}
