# Input connector

Some games read the mouse and keyboard straight from the hardware. They never see the window messages that ZeroFrame's background mode sends, so by default they can only be tested in foreground mode. A build made for testing can offer an **input connector** instead: a local pipe on which it accepts input and feeds it to its own input system. ZeroFrame finds it by itself; nothing has to be configured.

With a connector, the window can be covered while you work in other windows. Your mouse and keyboard do not reach the game, and the test does not touch yours. The game's own hit testing, focus and key handling still decide what a click does, so it remains a black-box test.

For Unity, use the ready-made script in [`connectors/unity`](../connectors/unity/ZeroFrameInput.cs). For anything else, implement the protocol below.

## Finding the connector (Windows)

The game creates the named pipe `\\.\pipe\zeroframe-input-<its process id>` (byte mode, one client at a time). ZeroFrame looks for it before each background input and uses it only if the pipe belongs to the process being tested.

- Offer it in test builds only, and only when asked to (e.g. a command line argument). Whoever can write to the pipe can operate the game.
- Allow only the current user, and refuse remote clients.

## Protocol, version 1

UTF-8 text, one JSON object per line. ZeroFrame sends a command and waits for one line in reply before it sends the next:

- `{"ok":true}` once the game has *processed* the input, not when it was merely queued. For a click that is after the frame that saw the button go up.
- `{"ok":false,"error":"..."}` when it could not. The text is shown to the tester.

`x`, `y` are shares (0 to 1) of the window's client area, from the top-left corner.

| Command | Meaning |
|---|---|
| `{"do":"hello","version":1}` | Always first. Reply `{"ok":true,"version":1,"messages":[...]}`, see below |
| `{"do":"move","x":0.5,"y":0.5}` | Move the pointer |
| `{"do":"click","x":0.5,"y":0.5,"button":"left","count":1}` | Move there and click `count` times; `left`, `right` or `middle` |
| `{"do":"drag","x":0.1,"y":0.5,"x2":0.9,"y2":0.5,"ms":300}` | Press the left button at `x`,`y`, move to `x2`,`y2` within `ms`, release |
| `{"do":"aim","dx":120,"dy":-40,"steps":8}` | Relative mouse movement in pixels, right and down positive, spread over `steps` frames |
| `{"do":"scroll","x":0.5,"y":0.5,"dx":0,"dy":-3}` | Turn the wheel there, in notches; up and right positive |
| `{"do":"key_down","key":"w"}`, `{"do":"key_up","key":"w"}` | Hold a key, release it |
| `{"do":"text","text":"hello"}` | Type text |

Keys: `a`-`z`, `0`-`9`, `f1`-`f12`, `enter`, `esc`, `space`, `tab`, `backspace`, `delete`, `insert`, `home`, `end`, `pageup`, `pagedown`, `left`, `right`, `up`, `down`, `shift`, `rshift`, `ctrl`, `rctrl`, `alt`, `ralt`, `win`, `rwin`, `capslock`, and `` ; = , - . / ` [ \ ] ' ``.

**`messages`**: kinds of input the game (also) reads from window messages, `"text"` and/or `"keys"`. ZeroFrame then sends these as window messages, too. Text fields often take their characters from there although the game itself does not; the connector may then answer `text` with `{"ok":true}` and do nothing.

## What the game has to take care of

- **While a client is connected**: keep running without focus, do not pause or lower the frame rate because of it, and ignore the real mouse and keyboard.
- **When the client disconnects**, for whatever reason: release every key and button, and put back every setting it changed.
