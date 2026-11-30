// Sidebar tints for projects. The server stores an index into this list per
// folder (ad-config's PROJECT_COLOR_COUNT is its length); -1 is no tint. Saved
// indexes must keep their color, so new colors go at the end.
type ProjectColor = { name: string; hue: number; saturation: number; lightness: number }

const color = (name: string, hue: number, saturation = 65, lightness = 55): ProjectColor =>
  ({ name, hue, saturation, lightness })

export const PROJECT_COLORS: ProjectColor[] = [
  color('青', 210), color('緑', 145), color('オレンジ', 28), color('紫', 275), color('ピンク', 340), color('青緑', 175),
  color('黄', 48), color('赤', 0), color('藍', 235), color('黄緑', 95), color('赤紫', 305), color('水色', 192),
  color('珊瑚', 10, 85, 74), color('クリーム', 46, 80, 74), color('ミント', 150, 52, 73),
  color('空', 205, 85, 77), color('藤', 258, 70, 77), color('桜', 332, 80, 80),
  color('茶', 22, 45, 40), color('オリーブ', 66, 52, 36), color('深緑', 135, 50, 32),
  color('紺', 220, 62, 36), color('ワイン', 345, 58, 36), color('灰', 215, 10, 55),
]

/** Picker order: vivid, then pale, then deep, each by hue. */
export const PROJECT_COLOR_ORDER = [
  7, 2, 6, 9, 1, 5,
  11, 0, 8, 3, 10, 4,
  12, 13, 14, 15, 16, 17,
  18, 19, 20, 21, 22, 23,
]

/** Same start as the server's, for a folder it has not colored. */
function preferredColor(path: string) {
  let hash = 0
  for (const char of path) hash = (hash * 31 + char.codePointAt(0)!) >>> 0
  return hash % 12
}

export function projectColor(colors: Record<string, number> | undefined, path: string) {
  const value = colors?.[path]
  return typeof value === 'number' && value >= -1 && value < PROJECT_COLORS.length ? value : preferredColor(path)
}
