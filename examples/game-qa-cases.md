# 游戏黑盒自然语言测试用例集（Markdown / 纯文本直接驱动 AI 执行）
# 用法示例：
#   zeroframe suite examples/game-qa-cases.md --window "MyGame" --model qwen:qwen3-vl-plus --trace-dir runs/qa
#   zeroframe suite examples/game-qa-cases.md --window "MyGame" --model doubao:doubao-seed-2-2-turbo
#   zeroframe suite examples/game-qa-cases.md --window "MyGame" --model claude-cli:sonnet

窗口: MyGame
重试: 1
最大步数: 15

## 用例1：标题画面进入游戏大厅
1. 在标题界面找到并点击「开始游戏 / PLAY」按钮
2. 等待加载进度条或过场动画完全结束
预期：画面成功进入游戏大厅，没有黑屏、闪退或报错弹窗

## 用例2：角色疾跑、3D 镜头旋转与跳跃
1. 按住 W+Shift 向前疾跑约 1.5 秒
2. 使用相对鼠标向右转动 3D 镜头观察周围场景
3. 按下空格键跳跃一次
预期：角色位置与镜头视角发生明显变化，画面流畅无冻帧

## 用例3：打开商城并安全返回大厅
1. 在大厅点击「商城 / Shop」图标打开商城弹窗
2. 检查商品列表和价格是否正常渲染
3. 按 ESC 键或点击关闭按钮返回大厅
预期：商城可正常打开且能无异常返回大厅
