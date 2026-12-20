"""Deterministic USD geometry for native/WebRTC occlusion A/B/C qualification."""
import argparse
from pathlib import Path


def cube(name, x, y, z, sx=1, sy=1, sz=1):
    return f'''    def Cube "{name}" {{
        double size = 1
        double3 xformOp:translate = ({x}, {y}, {z})
        double3 xformOp:scale = ({sx}, {sy}, {sz})
        uniform token[] xformOpOrder = ["xformOp:translate", "xformOp:scale"]
    }}'''


def generate(dense):
    out = ['#usda 1.0', '(defaultPrim = "World"\n metersPerUnit = 1\n upAxis = "Y")', 'def Xform "World" {']
    if dense:
        out.append(cube("Occluder", 0, 7, 0, 18, 14, 1))
    for row in range(24):
        for col in range(32):
            x = (col - 15.5) * (0.50 if dense else 1.25)
            y = 0.6 + (row % 12) * 0.9
            z = -3 - (row // 12) * (3 if dense else 8)
            out.append(cube(f"Part_{row:02}_{col:02}", x, y, z, 0.4, 0.65, 0.4))
    out.append(cube("Ground", 0, -0.5, -4, 48, 1, 24))
    out.append(cube("OffCameraCaster", -24, 6, -3, 5, 10, 5))
    out.append('''    def DistantLight "Sun" {
        float inputs:intensity = 1
        float3 xformOp:rotateXYZ = (-45, 50, 0)
        uniform token[] xformOpOrder = ["xformOp:rotateXYZ"]
    }''')
    out.append('}')
    return '\n'.join(out) + '\n'


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    for name in ('dense', 'sparse'):
        (args.output / f'{name}.usda').write_text(generate(name == 'dense'), encoding='utf-8')
