"""Regenerate the checked-in Iris model weights with scikit-learn's Iris dataset."""

import json
from pathlib import Path

from sklearn.datasets import load_iris

folder = Path(__file__).resolve().parent
data = load_iris()
for stride, path in [(1, "weights/model.json"), (2, "variants/model-v3.json")]:
    model = []
    for i, label in enumerate(data.target_names):
        rows = data.data[data.target == i][::stride]
        model.append(
            {"label": str(label), "center": rows.mean(axis=0).round(5).tolist()}
        )
    (folder / path).write_text(json.dumps(model, indent=2) + "\n")
