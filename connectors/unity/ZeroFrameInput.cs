// ZeroFrame input connector for Unity (Windows, new Input System).
//
// Lets ZeroFrame operate a test build whose window is in the background, without the real mouse and
// keyboard. Copy this file into the project; nothing else is needed. It is compiled into
// development builds and the Editor only, and does nothing unless the game is started with
//
//     Game.exe -zeroframe-input
//
// A game that pauses or slows down by itself when it loses focus has to be told not to while a test
// runs: subscribe to ZeroFrameInput.Attached.
//
// Protocol: docs/input-connector.md. License: MIT OR Apache-2.0, like the rest of ZeroFrame.
#if ENABLE_INPUT_SYSTEM && (UNITY_EDITOR_WIN || (UNITY_STANDALONE_WIN && DEVELOPMENT_BUILD))
using System;
using System.Collections;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;
using UnityEngine;
using UnityEngine.InputSystem;
using UnityEngine.InputSystem.LowLevel;

public sealed class ZeroFrameInput : MonoBehaviour
{
    /// Called on the main thread with true when a tester connects and with false when it is gone.
    public static event Action<bool> Attached;

    [Serializable]
    private class Command
    {
        // `do` is a C# keyword; @do is the field `do`.
        public string @do;
        public float x, y, x2, y2, dx, dy;
        public int version, count, steps, ms;
        public string button, key, text;
    }

    private sealed class Request
    {
        public Command Command;
        public string Reply;
        public readonly ManualResetEventSlim Done = new ManualResetEventSlim();
    }

    private const string Ok = "{\"ok\":true}";

    private readonly ConcurrentQueue<Request> requests = new ConcurrentQueue<Request>();
    private readonly HashSet<Key> held = new HashSet<Key>();
    private readonly List<InputDevice> silenced = new List<InputDevice>();
    private volatile bool quitting;
    private NamedPipeServerStream pipe;
    private Mouse mouse;
    private Keyboard keyboard;
    private Vector2 position;
    private InputSettings.BackgroundBehavior behaviorBefore;
    private bool runInBackgroundBefore;

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void StartIfAsked()
    {
        if (Array.IndexOf(Environment.GetCommandLineArgs(), "-zeroframe-input") < 0) return;
        var host = new GameObject("ZeroFrameInput") { hideFlags = HideFlags.HideAndDontSave };
        DontDestroyOnLoad(host);
        host.AddComponent<ZeroFrameInput>();
    }

    private void Awake()
    {
        new Thread(Serve) { IsBackground = true, Name = "ZeroFrameInput" }.Start();
        StartCoroutine(Work());
    }

    private void OnDestroy()
    {
        quitting = true;
        pipe?.Dispose();
        Detach();
    }

    // --- The pipe, on its own thread ---------------------------------------------------------------

    private void Serve()
    {
        var name = "zeroframe-input-" + System.Diagnostics.Process.GetCurrentProcess().Id;
        while (!quitting)
        {
            try
            {
                using (pipe = OpenPipe(name))
                {
                    pipe.WaitForConnection();
                    var utf8 = new UTF8Encoding(false);
                    var reader = new StreamReader(pipe, utf8);
                    var writer = new StreamWriter(pipe, utf8) { AutoFlush = true, NewLine = "\n" };
                    string line;
                    while (!quitting && (line = reader.ReadLine()) != null)
                        writer.WriteLine(Ask(line));
                }
            }
            catch (IOException) { }
            catch (ObjectDisposedException) { }
            catch (Exception e)
            {
                Debug.LogError("ZeroFrameInput stopped: " + e);
                return;
            }
            finally
            {
                requests.Enqueue(new Request { Command = new Command { @do = "bye" } });
            }
        }
    }

    /// A pipe only the current user can open, and not from another computer. Unity's Mono does not
    /// implement PipeOptions.CurrentUserOnly, so Windows is asked directly.
    private static NamedPipeServerStream OpenPipe(string name)
    {
        const uint duplexOverlappedFirst = 0x40080003, byteModeNoRemote = 8;
        IntPtr token = IntPtr.Zero, user = IntPtr.Zero, sid = IntPtr.Zero, access = IntPtr.Zero;
        try
        {
            Check(OpenProcessToken(GetCurrentProcess(), 8 /* query */, out token));
            GetTokenInformation(token, 1 /* user */, IntPtr.Zero, 0, out var size);
            user = Marshal.AllocHGlobal(size);
            Check(GetTokenInformation(token, 1, user, size, out size));
            Check(ConvertSidToStringSid(Marshal.ReadIntPtr(user), out sid));
            Check(ConvertStringSecurityDescriptorToSecurityDescriptor(
                "D:P(A;;GA;;;" + Marshal.PtrToStringUni(sid) + ")", 1, out access, IntPtr.Zero));
            var security = new SecurityAttributes { Length = Marshal.SizeOf<SecurityAttributes>(), Descriptor = access };
            var handle = CreateNamedPipe(@"\\.\pipe\" + name, duplexOverlappedFirst, byteModeNoRemote, 1, 4096, 4096, 0, ref security);
            Check(!handle.IsInvalid);
            return new NamedPipeServerStream(PipeDirection.InOut, true, false, handle);
        }
        finally
        {
            if (access != IntPtr.Zero) LocalFree(access);
            if (sid != IntPtr.Zero) LocalFree(sid);
            if (user != IntPtr.Zero) Marshal.FreeHGlobal(user);
            if (token != IntPtr.Zero) CloseHandle(token);
        }
    }

    private static void Check(bool ok)
    {
        if (!ok) throw new Win32Exception(Marshal.GetLastWin32Error());
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct SecurityAttributes
    {
        public int Length;
        public IntPtr Descriptor;
        public int Inherit;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafePipeHandle CreateNamedPipe(string name, uint open, uint mode, uint instances,
        uint outBuffer, uint inBuffer, uint timeout, ref SecurityAttributes security);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ConvertStringSecurityDescriptorToSecurityDescriptor(string text, uint revision, out IntPtr descriptor, IntPtr size);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ConvertSidToStringSid(IntPtr sid, out IntPtr text);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr into, int size, out int needed);
    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    private string Ask(string line)
    {
        var request = new Request();
        try { request.Command = JsonUtility.FromJson<Command>(line); }
        catch (Exception) { return Error("not a JSON command"); }
        requests.Enqueue(request);
        while (!request.Done.Wait(200))
            if (quitting) return Error("the game is closing");
        return request.Reply;
    }

    private static string Error(string why)
    {
        return "{\"ok\":false,\"error\":\"" + why.Replace("\\", "\\\\").Replace("\"", "\\\"") + "\"}";
    }

    // --- The input, on the main thread ---------------------------------------------------------------

    private IEnumerator Work()
    {
        while (true)
        {
            if (!requests.TryDequeue(out var request))
            {
                yield return null;
                continue;
            }
            request.Reply = Ok;
            var steps = Run(request);
            while (true)
            {
                try { if (!steps.MoveNext()) break; }
                catch (Exception e) { request.Reply = Error(e.Message); break; }
                yield return steps.Current;
            }
            request.Done.Set();
        }
    }

    private IEnumerator Run(Request request)
    {
        var c = request.Command;
        if (c.@do == "bye") { Detach(); yield break; }
        if (c.@do == "hello")
        {
            Attach();
            // Text fields take characters and editing keys from window messages.
            request.Reply = "{\"ok\":true,\"version\":1,\"messages\":[\"text\",\"keys\"]}";
            yield return null;
            yield break;
        }
        if (mouse == null) throw new InvalidOperationException("say hello first");
        switch (c.@do)
        {
            case "move":
                Point(At(c.x, c.y));
                yield return null;
                break;
            case "click":
            {
                var button = c.button == "right" ? MouseButton.Right
                    : c.button == "middle" ? MouseButton.Middle : MouseButton.Left;
                Point(At(c.x, c.y));
                yield return null;
                for (var i = 0; i < Mathf.Max(1, c.count); i++)
                {
                    Point(position, button);
                    yield return null;
                    Point(position);
                    yield return null;
                }
                break;
            }
            case "drag":
            {
                Vector2 from = At(c.x, c.y), to = At(c.x2, c.y2);
                Point(from);
                yield return null;
                Point(from, MouseButton.Left);
                yield return null;
                var start = Time.realtimeSinceStartup;
                for (var k = 0f; k < 1f;)
                {
                    k = Mathf.Clamp01((Time.realtimeSinceStartup - start) * 1000f / Mathf.Max(1, c.ms));
                    Point(Vector2.Lerp(from, to, k), MouseButton.Left);
                    yield return null;
                }
                Point(to);
                yield return null;
                break;
            }
            case "aim":
            {
                var frames = Mathf.Clamp(c.steps, 1, 600);
                for (var i = 0; i < frames; i++)
                {
                    // Down is positive for ZeroFrame, up for Unity. The pointer itself stays put.
                    Send(new MouseState { position = position, delta = new Vector2(c.dx, -c.dy) / frames });
                    yield return null;
                }
                Point(position);
                yield return null;
                break;
            }
            case "scroll":
                Point(At(c.x, c.y));
                yield return null;
                for (var i = 0; i < Mathf.Max(Mathf.Abs(c.dx), Mathf.Abs(c.dy)); i++)
                {
                    var notch = new Vector2(i < Mathf.Abs(c.dx) ? Mathf.Sign(c.dx) : 0f, i < Mathf.Abs(c.dy) ? Mathf.Sign(c.dy) : 0f);
                    Send(new MouseState { position = position, scroll = notch * 120f });
                    yield return null;
                }
                Point(position);
                yield return null;
                break;
            case "key_down":
            case "key_up":
                if (!Keys.TryGetValue(c.key ?? "", out var key)) throw new ArgumentException("unknown key " + c.key);
                if (c.@do == "key_down") held.Add(key); else held.Remove(key);
                SendKeys();
                yield return null;
                break;
            case "text":
                // Arrives as window messages.
                break;
            default:
                throw new ArgumentException("unknown command " + c.@do);
        }
    }

    private static Vector2 At(float x, float y)
    {
        return new Vector2(x * Screen.width, (1f - y) * Screen.height);
    }

    private void Point(Vector2 to, MouseButton? pressed = null)
    {
        var state = new MouseState { position = to, delta = to - position };
        if (pressed.HasValue) state = state.WithButton(pressed.Value);
        position = to;
        Send(state);
    }

    private void Send(MouseState state) { InputSystem.QueueStateEvent(mouse, state); }

    private void SendKeys()
    {
        var keys = new Key[held.Count];
        held.CopyTo(keys);
        InputSystem.QueueStateEvent(keyboard, new KeyboardState(keys));
    }

    private void Attach()
    {
        if (mouse != null) return;
        runInBackgroundBefore = Application.runInBackground;
        behaviorBefore = InputSystem.settings.backgroundBehavior;
        Application.runInBackground = true;
        InputSystem.settings.backgroundBehavior = InputSettings.BackgroundBehavior.IgnoreFocus;
        // The user's own mouse and keyboard must not take part, even in the game's window.
        foreach (var device in InputSystem.devices)
            if (device.enabled && (device is Pointer || device is Keyboard)) silenced.Add(device);
        foreach (var device in silenced) InputSystem.DisableDevice(device);
        mouse = InputSystem.AddDevice<Mouse>("ZeroFrameMouse");
        keyboard = InputSystem.AddDevice<Keyboard>("ZeroFrameKeyboard");
        mouse.MakeCurrent();
        keyboard.MakeCurrent();
        position = new Vector2(Screen.width / 2f, Screen.height / 2f);
        Attached?.Invoke(true);
        // A real device reports its state when it appears. Games that wait for that would otherwise
        // take the first key or button for it and swallow it.
        SendKeys();
        Point(position);
    }

    private void Detach()
    {
        if (mouse == null) return;
        held.Clear();
        InputSystem.RemoveDevice(mouse);
        InputSystem.RemoveDevice(keyboard);
        mouse = null;
        keyboard = null;
        foreach (var device in silenced)
            if (device.added) InputSystem.EnableDevice(device);
        silenced.Clear();
        InputSystem.settings.backgroundBehavior = behaviorBefore;
        Application.runInBackground = runInBackgroundBefore;
        Attached?.Invoke(false);
    }

    private static readonly Dictionary<string, Key> Keys = NamedKeys();

    private static Dictionary<string, Key> NamedKeys()
    {
        var keys = new Dictionary<string, Key>
        {
            ["enter"] = Key.Enter, ["esc"] = Key.Escape, ["space"] = Key.Space, ["tab"] = Key.Tab,
            ["backspace"] = Key.Backspace, ["delete"] = Key.Delete, ["insert"] = Key.Insert,
            ["home"] = Key.Home, ["end"] = Key.End, ["pageup"] = Key.PageUp, ["pagedown"] = Key.PageDown,
            ["left"] = Key.LeftArrow, ["right"] = Key.RightArrow, ["up"] = Key.UpArrow, ["down"] = Key.DownArrow,
            ["shift"] = Key.LeftShift, ["rshift"] = Key.RightShift, ["ctrl"] = Key.LeftCtrl, ["rctrl"] = Key.RightCtrl,
            ["alt"] = Key.LeftAlt, ["ralt"] = Key.RightAlt, ["win"] = Key.LeftMeta, ["rwin"] = Key.RightMeta,
            ["capslock"] = Key.CapsLock, [";"] = Key.Semicolon, ["="] = Key.Equals, [","] = Key.Comma,
            ["-"] = Key.Minus, ["."] = Key.Period, ["/"] = Key.Slash, ["`"] = Key.Backquote,
            ["["] = Key.LeftBracket, ["\\"] = Key.Backslash, ["]"] = Key.RightBracket, ["'"] = Key.Quote,
        };
        for (var i = 0; i < 26; i++) keys[((char)('a' + i)).ToString()] = Key.A + i;
        for (var i = 1; i <= 9; i++) keys[i.ToString()] = Key.Digit1 + (i - 1);
        keys["0"] = Key.Digit0;
        for (var i = 1; i <= 12; i++) keys["f" + i] = Key.F1 + (i - 1);
        return keys;
    }
}
#endif
