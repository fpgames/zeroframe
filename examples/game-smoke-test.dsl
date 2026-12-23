# ZeroFrame Black-Box Game Smoke Test Example (0-1000 normalized window coordinates)
# Run with:
#   zeroframe exec examples/game-smoke-test.dsl --window "MyGame" --trace-dir runs

# 1. Click "Start Game" button near bottom-center of the game window
click 500 720

# 2. Wait for loading screen transition (256x160 luma diff, no fixed blind sleep!)
wait_change 8000
wait_stable 3000
checkpoint "entered_world"

# 3. Move forward while sprinting (hardware ScanCode + timed chord hold)
hold w+shift 1500

# 4. Pan 3D camera smoothly to the right (relative mouse deltas)
aim 240 -20 12
checkpoint "after_camera_pan"

# 5. Open inventory / pause menu and verify response
press esc
wait_stable 1000
checkpoint "pause_menu"
done "Game smoke test script finished"
