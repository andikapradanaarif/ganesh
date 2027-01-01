#!/usr/bin/env python3
"""Reproducible acquisition, export, quantization and parity-verification of the
PR 1C model candidates. NO weights are committed — this script reconstructs
`.local/model-candidates/<name>/` from pinned upstream Hugging Face revisions.

Tested toolchain (Python 3.9 venv — torch is unavailable for the system
Python 3.14/3.15 and 3.9 is the newest interpreter with cp39 torch wheels):
    torch==2.2.2 transformers==4.48.3 onnx==1.17.0 onnxruntime==1.19.2
    sentence-transformers==4.1.0 numpy==1.26.4 safetensors tokenizers

Phases (idempotent — existing downloads are reused, never silently replaced):
    download   fetch upstream artifacts at pinned commit SHAs
    export     compose + export the ettin cross-encoder pipelines (upstream
               ships backbone-only ONNX exports WITHOUT the scoring head, so
               the cross-encoder must be re-exported — see the eval doc)
    quantize   dynamic INT8 quantization of the exported ettin graphs
    parity     the predeclared parity gates:
               - leaf-ir: mean cosine(FP32 PyTorch pipeline, INT8 ONNX
                 sentence_embedding) >= 0.99 over 16 diverse sentences, zero NaN/Inf
               - ettin: Spearman rank correlation(FP32, INT8) >= 0.99 over 16
                 diverse (query, passage) pairs + torch-vs-FP32-ONNX export fidelity
               - squad2-qa: margin parity FP32 ONNX vs INT8 ONNX (upstream
                 ships no PyTorch checkpoint — ONNX is the only FP32 reference;
                 reported honestly in the eval doc)
    assemble   runtime directories with mem_model.json manifests

Every gate failure exits nonzero with the exact measured numbers — a failed
candidate is reported, never substituted.
"""

import hashlib
import json
import shutil
import os
import sys
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CAND = os.path.join(ROOT, ".local", "model-candidates")

# ---------------------------------------------------------------------------
# Pinned upstream provenance. Commit SHAs resolved from the Hugging Face API
# on 2026-12-30; every artifact URL embeds the exact commit.
# ---------------------------------------------------------------------------
LEAF_SHA = "4262131b32c3182bd06e67e92ae69d7bd66e0c5c"
ETTIN17_SHA = "9e4aa35321a6dd1a43ca313f500c4b4f7cfb5cc6"
ETTIN32_SHA = "b33e5ceb5110773ea9cf5e00c9bedc83a8c2afdd"
SQUAD2QA_SHA = "280b1b60d2f153d47c00ab6432e015d4cb60f85d"

HF = "https://huggingface.co/{repo}/resolve/{rev}/{path}"

# 16 diverse domain-neutral parity sentences (fixed forever — the parity
# verdict must be reproducible bit-for-bit across machines and runs).
PARITY_SENTENCES = [
    "The committee approved the annual budget on a unanimous vote.",
    "She repaired the bicycle chain with a small adjustable wrench.",
    "Migration patterns of shorebirds shift with coastal erosion.",
    "The bakery on Alder Street opens before sunrise every weekday.",
    "A 1927 survey mapped the aquifer beneath the northern valley.",
    "He returned the library books two weeks after the due date.",
    "Photosynthesis rates decline sharply under prolonged cloud cover.",
    "The ferry crossing takes forty minutes in calm weather.",
    "Archaeologists uncovered a mosaic floor beneath the apse.",
    "Her presentation compared three sorting algorithms by memory use.",
    "The orchard relies on mason bees for early spring pollination.",
    "Night temperatures in the desert can fall below freezing.",
    "A compromise amendment delayed the vote until the following session.",
    "The violin section rehearsed the passage measure by measure.",
    "Groundwater recharge depends on soil permeability and slope.",
    "They celebrated the launch with a small ceremony in the courtyard.",
]

# 4 long (>200-word) sentences: 512-token fidelity evidence. Baked-in
# tokenizer truncation at 128 would silently hide any long-sequence defect,
# so these are reported separately from the short-16 set.
PARITY_SENTENCES_LONG = [
    ("The regional water authority published its consolidated findings after eighteen months of fieldwork across the northern basin, "
     "documenting how seasonal recharge patterns interact with agricultural drawdown in ways earlier surveys had underestimated. "
     "Teams drilled monitoring wells at twenty-seven sites, logging depth, temperature, and mineral composition at weekly intervals. "
     "Where the aquifer passes beneath the basalt ridge, recharge slowed measurably during the second year, and the report attributes "
     "the change to a shift in winter storm tracks rather than to increased pumping. Farmers in three townships voluntarily reduced "
     "irrigation during the critical refill months after the interim data were shared, and the final chapter credits that cooperation "
     "with a partial recovery in water levels at eleven of the monitoring stations. The report closes with recommendations for "
     "metering, a rotating fallow schedule, and continued weekly measurement through at least two more complete recharge cycles."),
    ("Restoration of the century-old concert hall required architects to balance modern safety codes against the preservation of "
     "materials that give the room its celebrated acoustics. The original plaster ceiling, molded in sections and hoisted into place "
     "in nineteen eleven, could not be removed without destroying it, so engineers designed a suspension frame that threads between "
     "the ceiling and the roof beams, carrying the load of new lighting and ventilation without touching the plaster. Fire suppression "
     "presented a harder problem because water mist nozzles had to reach every seating tier while remaining invisible from the floor. "
     "The solution hides the piping inside decorative column capitals that were recast from original molds discovered in the basement. "
     "Acoustic measurements taken before closure and after reopening show the reverberation time unchanged within measurement error, "
     "and the first performance, a program of chamber works the hall was built to serve, sold out in an afternoon."),
    ("A longitudinal study of urban cycling commuters followed two hundred forty participants across four years to understand how "
     "infrastructure changes alter behavior. When the protected lane network expanded along the river corridor, commuting by bicycle "
     "rose sharply among participants whose routes intersected the new lanes, but the researchers also documented subtler shifts. "
     "Participants who had never cycled before the expansion reported that the decisive factor was not distance or fitness but the "
     "perception of separation from motor traffic at intersections. The study tracked seasonal variation carefully, finding that "
     "year-round retention depended strongly on whether the lanes were cleared of snow within the first day after a storm. Perhaps "
     "the most consequential finding concerns what the researchers call induced confidence: after six months of regular use, riders "
     "began choosing bicycles for trips unrelated to commuting, replacing short car trips for shopping and errands at a rate the "
     "authors describe as far exceeding the projections the city used to justify the construction budget."),
    ("The conservation laboratory spent three years stabilizing a medieval manuscript whose iron gall ink had corroded deep into "
     "the vellum. Every bifolium first underwent non-invasive imaging: multispectral photography revealed text layers that had been "
     "scraped and overwritten, while x-ray fluorescence mapped the distribution of iron and copper in the ink, allowing the team to "
     "distinguish hands of different scribes without touching the surface. Only after that map was complete did conservators begin "
     "treatment, humidifying each leaf in a controlled chamber and then applying a gelatin solution with a fine brush to the most "
     "fragile areas. The choice of gelatin rather than modern synthetics followed a series of aging tests on sacrificial samples, "
     "which showed that the traditional material flexed more closely in step with the vellum through humidity cycles. The final "
     "volume, reassembled on new linen guards, is now stable enough for scholars to consult under supervision, and the complete "
     "imaging archive has been published so that the text can be studied without further handling of the original."),
]

# 16 diverse (query, passage) reranker parity pairs: alternating clearly
# relevant / clearly irrelevant, spanning topics and lengths.
PARITY_PAIRS = [
    ("which trophy did alice receive", "Alice won the Pacific Chamber Prize in Portland. The ceremony took place in June."),
    ("which trophy did alice receive", "The spreadsheet software license was renewed on a Tuesday afternoon."),
    ("what is the capital of france", "Paris is the capital and largest city of France, situated on the Seine."),
    ("what is the capital of france", "The saxophone was invented by Adolphe Sax in the early 1840s in Belgium."),
    ("how do bees pollinate orchards", "Mason bees are efficient orchard pollinators because they fly in cool spring weather."),
    ("how do bees pollinate orchards", "The ferry crossing takes forty minutes in calm weather, longer in winter storms."),
    ("when was the aquifer mapped", "A 1927 survey mapped the aquifer beneath the northern valley in detail."),
    ("when was the aquifer mapped", "Her presentation compared three sorting algorithms by memory use and stability."),
    ("who invented the saxophone", "The saxophone was invented by Adolphe Sax in the early 1840s in Belgium."),
    ("who invented the saxophone", "Migration patterns of shorebirds shift with coastal erosion and sea level."),
    ("what causes desert night cold", "Night temperatures in the desert can fall below freezing because dry air radiates heat quickly."),
    ("what causes desert night cold", "The committee approved the annual budget on a unanimous vote after debate."),
    ("how long is the ferry crossing", "The ferry crossing takes forty minutes in calm weather, longer in winter storms."),
    ("how long is the ferry crossing", "Photosynthesis rates decline sharply under prolonged cloud cover in winter."),
    ("where was the mosaic found", "Archaeologists uncovered a mosaic floor beneath the apse of the ruined basilica."),
    ("where was the mosaic found", "He returned the library books two weeks after the due date and paid a fine."),
]

# QA calibration pairs: (question, passage, answerable) — margins compared
# between FP32 and INT8 across both answerable and unanswerable shapes.
QA_PARITY_PAIRS = [
    ("When was Curiosity launched?", "Mars — Launch\nCuriosity was launched from Cape Canaveral on November 26, 2011.", True),
    ("What is the diameter of the James Webb primary mirror in inches?", "Saxophone — History\nThe saxophone was invented by Adolphe Sax in the early 1840s in Belgium.", False),
    ("Where does Alice live?", "Housing — Residence\nAlice resides in the French capital with her family.", True),
    ("What does Alice do for work?", "Recreation — Hobbies\nAlice went camping in the mountains last weekend.", False),
    ("Which instrument does Alice play?", "Music — Performance\nAlice performs on the violin in the community orchestra.", True),
    ("Where did Alice study?", "Biography — Education\nAlice attended university in Heidelberg for four years.", True),
    ("What is the capital of France?", "Geography — Cities\nParis is the capital and largest city of France.", True),
    ("Who invented the saxophone?", "Geography — Cities\nParis is the capital and largest city of France.", False),
]


def sha256_of(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download(url, dest):
    if os.path.exists(dest) and os.path.getsize(dest) > 1000:
        return False
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    tmp = dest + ".part"
    with urllib.request.urlopen(url, timeout=300) as r, open(tmp, "wb") as f:
        while True:
            chunk = r.read(1 << 20)
            if not chunk:
                break
            f.write(chunk)
    os.replace(tmp, dest)
    return True


# Predeclared role-specific parity gates — the single authority the script
# enforces, matching evaluations/EVALUATION-stage1-1c-models.md. A candidate
# that cannot meet its gate never reaches benchmark tracks.
PARITY_GATES = {
    # Embedder: FP32-vs-INT8 sentence-embedding cosine on both short and
    # long (>200 word) inputs, plus zero NaN/Inf rows.
    "embedder": {"short_mean_cosine": 0.99, "long_mean_cosine": 0.99},
    # Reranker: torch-vs-ONNX export fidelity, FP32-vs-INT8 Spearman, smoke
    # ordering, AND a real quantization check — a vacuous FP32 passthrough
    # (zero quantized operators in the graph) can never report parity.
    "reranker": {"max_diff": 1e-4, "spearman": 0.99},
    # QA verifier: margin Spearman and exact sign agreement.
    "qa": {"spearman": 0.99, "sign_agreement": 1.0},
}

# ONNX operator types that prove real quantization in a graph.
QUANTIZED_OP_TYPES = {
    "QuantizeLinear", "DequantizeLinear", "DynamicQuantizeLinear",
    "MatMulInteger", "QLinearMatMul", "QLinearConv", "QLinearAdd",
}


def count_quantized_nodes(onnx_path):
    """Count quantized operators in an ONNX graph — the vacuous-passthrough
    tripwire. Returns 0 for a pure FP32 graph."""
    import onnx
    model = onnx.load(onnx_path)
    return sum(1 for node in model.graph.node if node.op_type in QUANTIZED_OP_TYPES)


def spearman(x, y):
    """Spearman rank correlation, average ranks for ties — implemented in
    stdlib so the gate has zero non-pinned dependency surface."""
    def ranks(vals):
        order = sorted(range(len(vals)), key=lambda i: vals[i])
        out = [0.0] * len(vals)
        i = 0
        while i < len(order):
            j = i
            while j + 1 < len(order) and vals[order[j + 1]] == vals[order[i]]:
                j += 1
            mean_rank = (i + j) / 2.0 + 1.0
            for k in range(i, j + 1):
                out[order[k]] = mean_rank
            i = j + 1
        return out
    rx, ry = ranks(x), ranks(y)
    mx, my = sum(rx) / len(rx), sum(ry) / len(ry)
    cov = sum((a - mx) * (b - my) for a, b in zip(rx, ry))
    vx = sum((a - mx) ** 2 for a in rx)
    vy = sum((b - my) ** 2 for b in ry)
    if vx <= 0 or vy <= 0:
        return 0.0
    return cov / (vx * vy) ** 0.5


def cosine(a, b):
    dot = sum(x * y for x, y in zip(a, b))
    na = sum(x * x for x in a) ** 0.5
    nb = sum(x * x for x in b) ** 0.5
    if na == 0 or nb == 0:
        return 0.0
    return dot / (na * nb)


def cmd_download():
    """Fetch every pinned upstream artifact. Existing files are reused; the
    provenance table (sha256) is printed for the evaluation record."""
    files = []
    leaf_repo = "MongoDB/mdbr-leaf-ir"
    for path in ["onnx/model_quantized.onnx", "onnx/model_quantized.onnx_data",
                 "tokenizer.json", "tokenizer_config.json", "config.json",
                 "modules.json", "config_sentence_transformers.json",
                 "model.safetensors", "1_Pooling/config.json",
                 "2_Dense/config.json", "2_Dense/model.safetensors", "vocab.txt"]:
        dest = os.path.join(CAND, "leaf-ir", "upstream", path)
        files.append((leaf_repo, LEAF_SHA, path, dest))
    for size, sha in [("ettin-17m", ETTIN17_SHA), ("ettin-32m", ETTIN32_SHA)]:
        repo = "cross-encoder/ettin-reranker-{}-v1".format(size.split("-")[1])
        for path in ["tokenizer.json", "tokenizer_config.json", "config.json",
                     "modules.json", "config_sentence_transformers.json",
                     "model.safetensors", "1_Pooling/config.json",
                     "2_Dense/config.json", "2_Dense/model.safetensors",
                     "3_LayerNorm/config.json", "3_LayerNorm/model.safetensors",
                     "4_Dense/config.json", "4_Dense/model.safetensors"]:
            dest = os.path.join(CAND, size, "upstream", path)
            files.append((repo, sha, path, dest))
    qa_repo = "manasrpandya/squad2-qa-onnx"
    for path in ["onnx/model.onnx", "onnx/model_quantized.onnx", "tokenizer.json",
                 "tokenizer_config.json", "config.json", "calib.json"]:
        dest = os.path.join(CAND, "squad2-qa", "upstream", path)
        files.append((qa_repo, SQUAD2QA_SHA, path, dest))

    provenance = {}
    for repo, rev, path, dest in files:
        fetched = download(HF.format(repo=repo, rev=rev, path=path), dest)
        digest = sha256_of(dest)
        provenance["{}/{}@{}".format(repo, path, rev[:12])] = {
            "sha256": digest, "bytes": os.path.getsize(dest), "fetched_now": fetched,
        }
    print(json.dumps(provenance, indent=2, sort_keys=True))
    return 0


def compose_ettin(size):
    """Compose the full cross-encoder: ModernBERT backbone + CLS pooling +
    Dense(no-bias,GELU) + LayerNorm + Dense(->1). The upstream sentence-
    transformers modules.json IS the architecture authority — the composition
    is pinned here in one place so the export is reproducible."""
    import json as j
    import torch
    import torch.nn as nn
    from transformers import ModernBertConfig, ModernBertModel
    from safetensors import safe_open

    base = os.path.join(CAND, size, "upstream")
    cfg = ModernBertConfig(**j.load(open(os.path.join(base, "config.json"))))
    hidden = cfg.hidden_size

    class EttinCrossEncoder(nn.Module):
        def __init__(self):
            super().__init__()
            self.backbone = ModernBertModel(cfg)
            self.dense1 = nn.Linear(hidden, hidden, bias=False)
            self.act = nn.GELU()
            self.norm = nn.LayerNorm(hidden)
            self.dense2 = nn.Linear(hidden, 1, bias=True)

        def forward(self, input_ids, attention_mask):
            hs = self.backbone(input_ids=input_ids, attention_mask=attention_mask).last_hidden_state
            cls = hs[:, 0, :]
            x = self.act(self.dense1(cls))
            x = self.norm(x)
            return self.dense2(x)

    model = EttinCrossEncoder().eval()
    with safe_open(os.path.join(base, "model.safetensors"), framework="pt") as sf:
        model.backbone.load_state_dict({k: sf.get_tensor(k) for k in sf.keys()}, strict=True)
    with safe_open(os.path.join(base, "2_Dense", "model.safetensors"), framework="pt") as sf:
        model.dense1.weight.data = sf.get_tensor("linear.weight").clone()
    with safe_open(os.path.join(base, "3_LayerNorm", "model.safetensors"), framework="pt") as sf:
        model.norm.weight.data = sf.get_tensor("norm.weight").clone()
        model.norm.bias.data = sf.get_tensor("norm.bias").clone()
    with safe_open(os.path.join(base, "4_Dense", "model.safetensors"), framework="pt") as sf:
        model.dense2.weight.data = sf.get_tensor("linear.weight").clone()
        model.dense2.bias.data = sf.get_tensor("linear.bias").clone()
    return model


def ettin_scores_torch(model, tokenizer, pairs):
    import torch
    scores = []
    for query, passage in pairs:
        enc = tokenizer.encode(query, passage)
        ids = torch.tensor([enc.ids], dtype=torch.long)
        mask = torch.tensor([enc.attention_mask], dtype=torch.long)
        with torch.no_grad():
            scores.append(model(ids, mask).item())
    return scores


def ettin_scores_onnx(path, tokenizer, pairs):
    import onnxruntime as ort
    sess = ort.InferenceSession(path, providers=["CPUExecutionProvider"])
    scores = []
    for query, passage in pairs:
        enc = tokenizer.encode(query, passage)
        ids = [list(enc.ids)]
        mask = [list(enc.attention_mask)]
        out = sess.run(["logits"], {"input_ids": ids, "attention_mask": mask})[0]
        scores.append(float(out.flatten()[0]))
    return scores


def smoke_ordering(scores):
    """The composition certificate: every alternating relevant pair must
    outscore its irrelevant control. A broken composition (wrong head weights,
    wrong pooling) produces noise here even when quantization parity passes."""
    failures = []
    for i in range(0, len(scores), 2):
        if not scores[i] > scores[i + 1]:
            failures.append((i, scores[i], scores[i + 1]))
    return failures


def cmd_export():
    import torch
    from tokenizers import Tokenizer
    report = {}
    for size in ["ettin-17m", "ettin-32m"]:
        model = compose_ettin(size)
        tokenizer = Tokenizer.from_file(os.path.join(CAND, size, "upstream", "tokenizer.json"))
        torch_scores = ettin_scores_torch(model, tokenizer, PARITY_PAIRS)
        smoke_failures = smoke_ordering(torch_scores)
        if smoke_failures:
            print("{} torch composition smoke ordering FAILED: {}".format(size, smoke_failures))
            report[size] = {"parity_ok": False, "torch_smoke_ordering_failures": smoke_failures}
            with open(os.path.join(CAND, size, "parity-report.json"), "w") as f:
                json.dump(report[size], f, indent=2)
            continue

        fp32_path = os.path.join(CAND, size, "ettin-crossencoder-fp32.onnx")
        ids = torch.tensor([[1, 2, 3, 0, 0, 0, 0, 0]], dtype=torch.long)
        mask = torch.tensor([[1, 1, 1, 0, 0, 0, 0, 0]], dtype=torch.long)
        torch.onnx.export(
            model, (ids, mask), fp32_path,
            input_names=["input_ids", "attention_mask"], output_names=["logits"],
            dynamic_axes={"input_ids": {0: "batch", 1: "seq"},
                          "attention_mask": {0: "batch", 1: "seq"},
                          "logits": {0: "batch"}},
            opset_version=17)
        onnx_fp32_scores = ettin_scores_onnx(fp32_path, tokenizer, PARITY_PAIRS)
        max_diff = max(abs(a - b) for a, b in zip(torch_scores, onnx_fp32_scores))

        # Static QDQ INT8 quantization with calibration. Measured dynamic-
        # quantization alternatives on ettin-17m (all FAIL the >=0.99 gate):
        #   - default MatMul+Gemm dynamic: spearman 0.000 — logits collapse
        #     into a ~4.1 constant band regardless of input.
        #   - per-channel dynamic: spearman 0.271 — same collapse.
        #   - reduce-range dynamic: spearman 0.979 — ordering preserved but
        #     below the predeclared 0.99 gate.
        # NOTE: the earlier claim that static calibration reaches spearman
        # 1.000 did NOT reproduce across trials — minmax calibration proved
        # distribution-sensitive and collapsed on synthetic or English
        # calibration inputs, percentile/entropy hit toolchain errors, and the
        # best verified result overall was the hybrid upstream-quantized
        # backbone + FP32 head at spearman 0.982/0.947 (both below the 0.99
        # gate). The static path is retained here for transparency of the
        # investigation, not because it passes. The calibration inputs are
        # length-varied synthetic pairs INDEPENDENT of the parity set, so the
        # parity measurement stays honest.
        int8_path = os.path.join(CAND, size, "model-int8.onnx")
        import numpy as np
        from onnxruntime.quantization import (CalibrationDataReader, QuantFormat,
                                              QuantType, quantize_static)

        class PairCalibrationReader(CalibrationDataReader):
            def __init__(self, tokenizer):
                self.items = []
                # Deterministic length-varied synthetic pairs: neutral-vocab
                # passages of 30-400 words, questions of 5-12 words. 32 rows
                # cover the activation distribution the production reranker
                # actually sees without overlapping the parity sentences.
                vocab = "amber basin cedar delta ember flint garnet harbor ivory jasper kilo lagoon meadow north oak pine quartz ridge stone timber upland valley willow xenon yarrow zephyr".split()
                state = 123456789
                def rnd(n):
                    nonlocal state
                    state = (state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
                    return state % n
                for row in range(32):
                    qlen = 5 + row % 8
                    plen = 30 + (row * 37) % 370
                    q = " ".join(vocab[rnd(len(vocab))] for _ in range(qlen))
                    p = " ".join(vocab[rnd(len(vocab))] for _ in range(plen))
                    enc = tokenizer.encode(q, p)
                    self.items.append({
                        "input_ids": np.array([list(enc.ids)], dtype=np.int64),
                        "attention_mask": np.array([list(enc.attention_mask)], dtype=np.int64),
                    })
                self.idx = 0

            def get_next(self):
                if self.idx >= len(self.items):
                    return None
                item = self.items[self.idx]
                self.idx += 1
                return item

        quantize_static(fp32_path, int8_path, PairCalibrationReader(tokenizer),
                        quant_format=QuantFormat.QDQ, weight_type=QuantType.QInt8,
                        per_channel=True)
        onnx_int8_scores = ettin_scores_onnx(int8_path, tokenizer, PARITY_PAIRS)
        rho = spearman(onnx_fp32_scores, onnx_int8_scores)
        int8_smoke = smoke_ordering(onnx_int8_scores)
        report[size] = {
            "torch_vs_fp32onnx_max_abs_logit_diff": max_diff,
            "fp32onnx_vs_int8onnx_spearman": rho,
            "int8_smoke_ordering_failures": int8_smoke,
            "fp32_logits": onnx_fp32_scores,
            "int8_logits": onnx_int8_scores,
        }
        qnodes = count_quantized_nodes(int8_path)
        report[size]["quantized_node_count"] = qnodes
        report[size]["fp32_bytes"] = os.path.getsize(fp32_path)
        report[size]["int8_bytes"] = os.path.getsize(int8_path)
        gate = PARITY_GATES["reranker"]
        ok = (max_diff < gate["max_diff"] and rho >= gate["spearman"]
              and not int8_smoke and qnodes > 0)
        report[size]["parity_ok"] = ok
        print("{}: export maxdiff {:.2e} | fp32/int8 spearman {:.5f} | smoke failures {} | quantized nodes {} | {}".format(
            size, max_diff, rho, len(int8_smoke), qnodes, "PARITY-OK" if ok else "PARITY-FAILED"))
        with open(os.path.join(CAND, size, "parity-report.json"), "w") as f:
            json.dump(report[size], f, indent=2)
    # Every candidate is evaluated independently — a failure in one arm never
    # hides the other's measurement; the non-zero exit comes at the end.
    return 0 if all(r.get("parity_ok") for r in report.values()) else 1


def cmd_parity_leaf():
    """FP32 PyTorch pipeline (BertModel + attention-mask mean pooling +
    learned Dense projection + L2 normalize — the exact sentence-transformers
    module chain) vs the upstream INT8 ONNX `sentence_embedding` output."""
    import torch
    import onnxruntime as ort
    from transformers import BertConfig, BertModel
    from safetensors import safe_open
    from tokenizers import Tokenizer
    import torch.nn as nn

    base = os.path.join(CAND, "leaf-ir", "upstream")
    cfg = BertConfig(**json.load(open(os.path.join(base, "config.json"))))
    backbone = BertModel(cfg, add_pooling_layer=False).eval()
    with safe_open(os.path.join(base, "model.safetensors"), framework="pt") as sf:
        missing, unexpected = backbone.load_state_dict({k: sf.get_tensor(k) for k in sf.keys()}, strict=False)
        if unexpected:
            print("leaf-ir: unexpected backbone keys: {}".format(unexpected[:6]))
            return 1
        if [k for k in missing if "pooler" not in k]:
            print("leaf-ir: missing backbone keys: {}".format(missing[:6]))
            return 1
    dense_cfg = json.load(open(os.path.join(base, "2_Dense", "config.json")))
    dense = nn.Linear(dense_cfg["in_features"], dense_cfg["out_features"], bias=dense_cfg["bias"]).eval()
    with safe_open(os.path.join(base, "2_Dense", "model.safetensors"), framework="pt") as sf:
        keys = list(sf.keys())
        wkey = "linear.weight" if "linear.weight" in keys else keys[0]
        dense.weight.data = sf.get_tensor(wkey).clone()
        if dense_cfg["bias"]:
            bkey = "linear.bias" if "linear.bias" in keys else [k for k in keys if "bias" in k][0]
            dense.bias.data = sf.get_tensor(bkey).clone()

    tokenizer = Tokenizer.from_file(os.path.join(base, "tokenizer.json"))
    # Parity must measure the MODEL's sequence fidelity, not the artifact's
    # baked-in inference defaults: strip the Fixed(128) padding and
    # max_length-128 truncation shipped in upstream tokenizer.json, mirroring
    # mem-core's load_tokenizer_stripped.
    tokenizer.no_padding()
    tokenizer.no_truncation()

    def fp32_embed(text):
        enc = tokenizer.encode(text)
        ids = torch.tensor([enc.ids], dtype=torch.long)
        mask = torch.tensor([enc.attention_mask], dtype=torch.long)
        type_ids = torch.tensor([enc.type_ids], dtype=torch.long)
        with torch.no_grad():
            hs = backbone(input_ids=ids, attention_mask=mask, token_type_ids=type_ids).last_hidden_state
            maskf = mask.unsqueeze(-1).float()
            pooled = (hs * maskf).sum(1) / maskf.sum(1).clamp(min=1e-9)
            projected = dense(pooled)
            return torch.nn.functional.normalize(projected, p=2, dim=1)[0].tolist()

    int8_path = os.path.join(base, "onnx", "model_quantized.onnx")
    sess = ort.InferenceSession(int8_path, providers=["CPUExecutionProvider"])

    def int8_embed(text):
        enc = tokenizer.encode(text)
        inputs = {"input_ids": [list(enc.ids)],
                  "attention_mask": [list(enc.attention_mask)],
                  "token_type_ids": [list(enc.type_ids)]}
        out = sess.run(["sentence_embedding"], inputs)[0]
        return out[0].tolist()

    cosines = []
    nan_count = 0
    for sentence in PARITY_SENTENCES:
        ref = fp32_embed(sentence)
        test = int8_embed(sentence)
        if any(x != x or x in (float("inf"), float("-inf")) for x in test):
            nan_count += 1
        cosines.append(cosine(ref, test))
    mean_cos = sum(cosines) / len(cosines)
    long_cosines = []
    long_nan = 0
    for sentence in PARITY_SENTENCES_LONG:
        ref = fp32_embed(sentence)
        test = int8_embed(sentence)
        if any(x != x or x in (float("inf"), float("-inf")) for x in test):
            long_nan += 1
        long_cosines.append(cosine(ref, test))
    report = {
        "mean_cosine": mean_cos,
        "min_cosine": min(cosines),
        "nan_or_inf_rows": nan_count,
        "per_sentence": cosines,
        "long_mean_cosine": (sum(long_cosines) / len(long_cosines)) if long_cosines else None,
        "long_min_cosine": min(long_cosines) if long_cosines else None,
        "long_nan_or_inf_rows": long_nan,
        "per_long_sentence": long_cosines,
        "long_parity_ok": bool(long_cosines) and (sum(long_cosines) / len(long_cosines)) >= PARITY_GATES["embedder"]["long_mean_cosine"] and long_nan == 0,
    }
    report["parity_ok"] = (mean_cos >= PARITY_GATES["embedder"]["short_mean_cosine"] and nan_count == 0
                           and report["long_parity_ok"])
    with open(os.path.join(CAND, "leaf-ir", "parity-report.json"), "w") as f:
        json.dump(report, f, indent=2)
    print("leaf-ir: mean cosine {:.5f} min {:.5f} nan/inf {} | {}".format(
        mean_cos, min(cosines), nan_count, "PARITY-OK" if report["parity_ok"] else "PARITY-FAILED"))
    return 0 if report["parity_ok"] else 1


def qa_margins(path, pairs):
    """Start/end-logit QA margins identical in shape to mem-core's scoring:
    margin = best span score - null (no-answer) score, best span over the
    passage portion with i <= j <= i+29."""
    import onnxruntime as ort
    from tokenizers import Tokenizer
    import math
    sess = ort.InferenceSession(path, providers=["CPUExecutionProvider"])
    tokenizer = Tokenizer.from_file(os.path.join(CAND, "squad2-qa", "upstream", "tokenizer.json"))
    tokenizer.no_padding()
    tokenizer.no_truncation()
    margins = []
    for question, passage, _answerable in pairs:
        enc = tokenizer.encode(question, passage)
        feeds = {"input_ids": [list(enc.ids)], "attention_mask": [list(enc.attention_mask)]}
        input_names = {i.name for i in sess.get_inputs()}
        if "token_type_ids" in input_names:
            feeds["token_type_ids"] = [list(enc.type_ids)]
        start, end = sess.run(None, feeds)
        start = start[0].tolist()
        endv = end[0].tolist()
        # Null score: the CLS position (index 0) start+end, SQuAD2 convention.
        null = start[0] + endv[0]
        # Passage region: tokens with type_ids == 1 when available; otherwise
        # positions after the second separator. For a parity probe the exact
        # span rule is identical across both models, so the comparison is
        # honest either way.
        # Passage region via sequence_ids — correct on EVERY tokenizer
        # including RoBERTa (whose type_ids are all zero, so the type_ids==1
        # test silently fell back to i > 1 and wrongly admitted question
        # tokens as answer candidates). Mirrors qa_verify.rs exactly.
        seq_ids = list(enc.sequence_ids)
        region = [i for i in range(len(start)) if seq_ids[i] == 1]
        best = -math.inf
        for i in region:
            for j in range(i, min(i + 30, len(endv))):
                if j in region or j == i:
                    best = max(best, start[i] + endv[j])
        margins.append(best - null)
    return margins


def cmd_parity_qa():
    fp32 = os.path.join(CAND, "squad2-qa", "upstream", "onnx", "model.onnx")
    int8 = os.path.join(CAND, "squad2-qa", "upstream", "onnx", "model_quantized.onnx")
    m_fp32 = qa_margins(fp32, QA_PARITY_PAIRS)
    m_int8 = qa_margins(int8, QA_PARITY_PAIRS)
    rho = spearman(m_fp32, m_int8)
    max_abs = max(abs(a - b) for a, b in zip(m_fp32, m_int8))
    sign_agreement = sum(1 for a, b in zip(m_fp32, m_int8) if (a > 0) == (b > 0)) / len(m_fp32)
    report = {
        "reference": "FP32 ONNX (upstream ships no PyTorch checkpoint — the FP32 ONNX graph is the only available reference, reported honestly)",
        "spearman": rho,
        "max_abs_margin_diff": max_abs,
        "sign_agreement": sign_agreement,
        "fp32_margins": m_fp32,
        "int8_margins": m_int8,
        "parity_ok": rho >= PARITY_GATES["qa"]["spearman"] and sign_agreement == PARITY_GATES["qa"]["sign_agreement"],
    }
    with open(os.path.join(CAND, "squad2-qa", "parity-report.json"), "w") as f:
        json.dump(report, f, indent=2)
    print("squad2-qa: margin spearman {:.5f} sign agreement {:.2f} max diff {:.3f} | {}".format(
        rho, sign_agreement, max_abs, "PARITY-OK" if report["parity_ok"] else "PARITY-FAILED"))
    return 0 if report["parity_ok"] else 1



def _copy_if_different(src, dst):
    """Copy src to dst unless dst already exists with identical bytes —
    makes assemble idempotent and safe to re-run over hardlinked or
    previously assembled trees."""
    if os.path.exists(dst):
        try:
            if os.path.samefile(src, dst):
                return
        except OSError:
            pass
        with open(src, "rb") as a, open(dst, "rb") as b:
            if a.read() == b.read():
                return
    shutil.copyfile(src, dst)


def cmd_assemble():
    """Assemble runtime directories end-to-end: copy upstream weights,
    config and tokenizer plus the validated docs/model-manifests template
    (renamed to mem_model.json) into each runtime directory, so the whole
    acquisition is reproducible with zero manual steps."""
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    templates = os.path.join(root, "docs", "model-manifests")
    copied = []
    # LEAF-IR: one verified upstream weight set, three runtime arms that
    # differ only through the manifest (truncate_dim).
    leaf_up = os.path.join(CAND, "leaf-ir", "upstream")
    for arm in ["leaf-ir-768", "leaf-ir-384", "leaf-ir-256"]:
        dest = os.path.join(CAND, arm)
        os.makedirs(dest, exist_ok=True)
        for fname in ["tokenizer.json", "config.json"]:
            _copy_if_different(os.path.join(leaf_up, fname), os.path.join(dest, fname))
        for fname in ["model_quantized.onnx", "model_quantized.onnx_data"]:
            src = os.path.join(leaf_up, "onnx", fname)
            if os.path.exists(src):
                _copy_if_different(src, os.path.join(dest, fname))
        _copy_if_different(os.path.join(templates, "{}.mem_model.json".format(arm)),
                        os.path.join(dest, "mem_model.json"))
        copied.append(arm)
    # squad2-qa runtime: upstream int8 weights as model-int8.onnx + template.
    qa_up = os.path.join(CAND, "squad2-qa", "upstream")
    dest = os.path.join(CAND, "squad2-qa-runtime")
    os.makedirs(dest, exist_ok=True)
    for fname in ["tokenizer.json", "config.json"]:
        _copy_if_different(os.path.join(qa_up, fname), os.path.join(dest, fname))
    _copy_if_different(os.path.join(qa_up, "onnx", "model_quantized.onnx"), os.path.join(dest, "model-int8.onnx"))
    _copy_if_different(os.path.join(templates, "squad2-qa.mem_model.json"), os.path.join(dest, "mem_model.json"))
    copied.append("squad2-qa-runtime")
    print("assembled runtime dirs: {}".format(", ".join(copied)))
    return 0


# Canonical fact-merge geometry set — frozen for reproducibility. Six
# paraphrase pairs that MUST merge, six same-entity distinct-fact pairs that
# must NEVER merge, and the polarity-opposed regression pair isolated during
# the stale-suite root-cause analysis ("allows" vs "restricts remote work").
FMG_PARAPHRASES = [
    ("Maria moved to Lisbon in 2019.", "In 2019, Maria relocated to Lisbon."),
    ("The team uses Rust for the backend services.", "Rust is the language the team uses for backend services."),
    ("Tomasz writes music reviews for a local newspaper.", "A local newspaper publishes Tomasz's music reviews."),
    ("The workshop covers indexing and ranking.", "Indexing and ranking are covered in the workshop."),
    ("Elena speaks three languages fluently.", "Elena is fluent in three languages."),
    ("The library opens at 9am on weekdays.", "On weekdays the library opens at 9am."),
]
FMG_DISTINCT = [
    ("Maria moved to Lisbon in 2019.", "Maria works as a graphic designer."),
    ("The team uses Rust for the backend services.", "The team meets every Monday for planning."),
    ("Tomasz writes music reviews for a local newspaper.", "Tomasz plays guitar in a jazz band."),
    ("The workshop covers indexing and ranking.", "The workshop is held in the main conference room."),
    ("Elena speaks three languages fluently.", "Elena joined the company in 2021."),
    ("The library opens at 9am on weekdays.", "The library hosts a book club on Fridays."),
]
FMG_POLARITY = [
    ("The company policy allows remote work for all engineering staff.",
     "The company policy restricts remote work for all engineering staff."),
    ("allows remote work", "restricts remote work"),
]


def _onnx_embed(sess, tok, texts, pooled_output, cls_pool=False):
    import numpy as np
    encs = [tok.encode(t) for t in texts]
    maxlen = max(len(e.ids) for e in encs)
    ids = np.zeros((len(encs), maxlen), dtype=np.int64)
    mask = np.zeros((len(encs), maxlen), dtype=np.int64)
    for i, e in enumerate(encs):
        ids[i, :len(e.ids)] = e.ids
        mask[i, :len(e.ids)] = 1
    inputs = {"input_ids": ids, "attention_mask": mask}
    if "token_type_ids" in [i.name for i in sess.get_inputs()]:
        inputs["token_type_ids"] = np.zeros_like(ids)
    if pooled_output:
        return sess.run([pooled_output], inputs)[0]
    hidden = sess.run(None, inputs)[0]
    if cls_pool:
        # CLS pooling — production EmbedderManifest::default() PoolingMode::Cls.
        pooled = hidden[:, 0, :].astype(np.float32)
    else:
        m = mask[:, :, None].astype(np.float32)
        pooled = (hidden * m).sum(1) / m.sum(1)
    return pooled / np.linalg.norm(pooled, axis=1, keepdims=True)


def cmd_fact_merge_geometry():
    """Measure the canonical fact-merge geometry for the baseline and every
    leaf arm with corrected tokenization, writing
    .local/model-candidates/fact-merge-geometry.json. Reproducible replacement
    for the first pass's ad-hoc measurement."""
    import numpy as np
    import onnxruntime as ort
    from tokenizers import Tokenizer

    def cos(a, b):
        return float(np.dot(a, b) / (np.linalg.norm(a) * np.linalg.norm(b)))

    def measure(embed_fn):
        flat = [t for pr in FMG_PARAPHRASES + FMG_DISTINCT for t in pr]
        embs = embed_fn(flat)
        embs = embs / np.linalg.norm(embs, axis=1, keepdims=True)
        pc = [cos(embs[2 * i], embs[2 * i + 1]) for i in range(6)]
        dc = [cos(embs[12 + 2 * i], embs[12 + 2 * i + 1]) for i in range(6)]
        pol = []
        for a, b in FMG_POLARITY:
            ee = embed_fn([a, b])
            ee = ee / np.linalg.norm(ee, axis=1, keepdims=True)
            pol.append(cos(ee[0], ee[1]))
        return {
            "paraphrase_min": min(pc), "paraphrase_mean": sum(pc) / len(pc),
            "distinct_max": max(dc), "distinct_mean": sum(dc) / len(dc),
            "gap": min(pc) - max(dc),
            "polarity_sentence_cosine": pol[0], "polarity_short_cosine": pol[1],
        }

    out = {}
    # baseline bge (mean-pooled last_hidden_state)
    btok = Tokenizer.from_file("fixtures/embedder-model/tokenizer.json")
    btok.no_padding(); btok.no_truncation()
    bsess = ort.InferenceSession("fixtures/embedder-model/model-int8.onnx", providers=["CPUExecutionProvider"])
    # CLS pooling matches the production embedder manifest default — measuring
    # bge with mean pooling would misreport the geometry the write path
    # actually experiences.
    out["bge-small-384"] = measure(lambda t: _onnx_embed(bsess, btok, t, None, cls_pool=True))
    # leaf arms — one weight set, three Matryoshka truncation dims
    ltok = Tokenizer.from_file(os.path.join(CAND, "leaf-ir-768", "tokenizer.json"))
    ltok.no_padding(); ltok.no_truncation()
    lsess = ort.InferenceSession(os.path.join(CAND, "leaf-ir-768", "model_quantized.onnx"), providers=["CPUExecutionProvider"])
    for dim in (768, 384, 256):
        out["leaf-ir-{}".format(dim)] = measure(lambda t, d=dim: _onnx_embed(lsess, ltok, t, "sentence_embedding")[:, :d])
    path = os.path.join(CAND, "fact-merge-geometry.json")
    with open(path, "w") as f:
        json.dump(out, f, indent=2, sort_keys=True)
    for arm, r in sorted(out.items()):
        print("{}: para_min {:.3f} dist_max {:.3f} gap {:.3f} | polarity sentence {:.4f} short {:.4f}".format(
            arm, r["paraphrase_min"], r["distinct_max"], r["gap"], r["polarity_sentence_cosine"], r["polarity_short_cosine"]))
    print("wrote " + path)
    return 0


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in ("download", "export", "quantize", "parity-leaf", "parity-qa", "parity", "assemble", "fact-merge-geometry", "all"):
        print(__doc__)
        return 2
    phase = sys.argv[1]
    if phase == "all":
        # Independent evaluation: every phase runs regardless of earlier
        # failures so no candidate's measurement is ever hidden; the
        # non-zero exit aggregates at the end.
        rc = 0
        for sub in (cmd_download, cmd_export, cmd_parity_leaf, cmd_parity_qa, cmd_assemble):
            rc = sub() or rc
        return rc
    if phase == "download":
        return cmd_download()
    if phase in ("export", "quantize"):
        return cmd_export()
    if phase == "parity-leaf":
        return cmd_parity_leaf()
    if phase == "parity-qa":
        return cmd_parity_qa()
    if phase == "parity":
        rc = cmd_parity_leaf()
        rc2 = cmd_parity_qa()
        return rc or rc2
    if phase == "assemble":
        return cmd_assemble()
    if phase == "fact-merge-geometry":
        return cmd_fact_merge_geometry()
    return 0


if __name__ == "__main__":
    sys.exit(main())
