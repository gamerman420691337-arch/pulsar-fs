"""Merge the anime detector into the FunGen detector: one model, FunGen's 10 classes.

    python scripts/proto/merge_anime.py FUNGEN.onnx ANIME.onnx OUT.onnx

FunGen finds anatomy in filmed video but not in drawn video; deepghs/anime_censor_detection
(MIT, labels nipple_f / penis / pussy) finds the penis and pussy in drawn video. Both are
Ultralytics YOLO graphs on the same 640x640 letterboxed RGB input with channel-major output,
so the merged graph runs both on the same input, maps anime penis -> class 0 and anime
pussy -> class 2 (nipples are dropped: FunGen's breast class means the whole breast), and
concatenates the candidate boxes: output [1, 14, 8400 + 8400]. Pulsar's decoder and NMS
treat it as one 10-class FunGen model.
"""
import sys

import numpy as np
import onnx
from onnx import helper, numpy_helper, version_converter, compose

fungen_path, anime_path, out_path = sys.argv[1:4]
fungen = onnx.load(fungen_path)
anime = version_converter.convert_version(onnx.load(anime_path), fungen.opset_import[0].version)
anime.ir_version = fungen.ir_version
anime = compose.add_prefix(anime, "anime/")
g, a = fungen.graph, anime.graph
fungen_out, anime_in, anime_out = g.output[0].name, a.input[0].name, a.output[0].name

nodes = list(g.node)
for n in nodes:  # FunGen's own output is renamed so the merged output can take the name output0
    n.output[:] = ["fungen/output0" if x == fungen_out else x for x in n.output]
    n.input[:] = ["fungen/output0" if x == fungen_out else x for x in n.input]
for n in a.node:  # feed the anime graph from the shared input
    n.input[:] = ["images" if x == anime_in else x for x in n.input]
    nodes.append(n)
consts = {
    "map/box_penis": np.array([0, 1, 2, 3, 5], np.int64),
    "map/pussy": np.array([6], np.int64),
    "map/one": np.array([4], np.int64),
    "map/seven": np.array([4] * 7, np.int64),
    "map/zero": np.array(0.0, np.float32),
}
inits = list(g.initializer) + list(a.initializer) + [numpy_helper.from_array(v, k) for k, v in consts.items()]
nodes += [
    helper.make_node("Gather", [anime_out, "map/box_penis"], ["map/a"], axis=1),
    helper.make_node("Gather", [anime_out, "map/one"], ["map/b0"], axis=1),
    helper.make_node("Mul", ["map/b0", "map/zero"], ["map/glans"]),
    helper.make_node("Gather", [anime_out, "map/pussy"], ["map/c"], axis=1),
    helper.make_node("Gather", [anime_out, "map/seven"], ["map/d0"], axis=1),
    helper.make_node("Mul", ["map/d0", "map/zero"], ["map/rest"]),
    helper.make_node("Concat", ["map/a", "map/glans", "map/c", "map/rest"], ["map/anime14"], axis=1),
    helper.make_node("Concat", ["fungen/output0", "map/anime14"], ["output0"], axis=2),
]
out = helper.make_tensor_value_info("output0", onnx.TensorProto.FLOAT, [1, 14, 16800])
graph = helper.make_graph(nodes, "fungen_plus_anime", list(g.input), [out], inits)
model = helper.make_model(graph, opset_imports=list(fungen.opset_import), ir_version=fungen.ir_version,
                          producer_name="pulsar merge_anime.py")
onnx.checker.check_model(model)
onnx.save(model, out_path)
print("wrote", out_path)
