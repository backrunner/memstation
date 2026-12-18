//! Per-sample attempt journal. Reserve before provider I/O. A missing reply
//! or an interrupted reservation remains a failure on every later resume.
use super::*;

pub(super) struct Attempts {
    path: PathBuf,
    receipts: Vec<Option<String>>,
}

impl Attempts {
    pub fn open(
        out: &Path,
        ordinal: usize,
        sample: &PipelineSample,
        modes: &[String],
        history: Option<&Path>,
    ) -> Result<Self> {
        let path = out
            .join("attempts")
            .join(format!("sample-{ordinal:05}.json"));
        let receipts: Vec<Option<String>> = if path.exists() {
            serde_json::from_slice(&fs::read(&path)?).context("invalid attempt journal")?
        } else {
            Vec::new()
        };
        let planned = sample
            .questions
            .iter()
            .flat_map(|q| modes.iter().map(move |mode| (q, mode)));
        if receipts.len() > sample.questions.len() * modes.len()
            || planned.skip(receipts.len()).any(|(q, m)| {
                out.join("answers")
                    .join(format!("{}-{m}.json", q.id))
                    .exists()
            })
        {
            bail!("answer without a matching reservation");
        }
        if !receipts.is_empty()
            && let Some(root) = history
            && (!root.join("history.json").is_file()
                || (0..sample.sessions.len())
                    .any(|i| !root.join(format!("session-{i:05}.json")).is_file()))
        {
            bail!("a completed history checkpoint is missing");
        }
        Ok(Self { path, receipts })
    }

    pub fn reserve(&mut self, index: usize) -> Result<()> {
        if self.receipts.len() != index {
            bail!("out-of-order answer reservation");
        }
        self.receipts.push(None);
        write_json_file(&self.path, &self.receipts, true)
    }

    pub fn record(&mut self, index: usize, path: &Path, binding: &str) -> Result<()> {
        self.receipts[index] = Some(digest(binding, &fs::read(path)?));
        write_json_file(&self.path, &self.receipts, true)
    }

    pub fn previous(
        &self,
        index: usize,
        path: &Path,
        binding: &str,
    ) -> Result<Option<PipelineAnswer>> {
        let Some(expected) = self.receipts.get(index) else {
            return Ok(None);
        };
        let raw = fs::read(path)?;
        if expected.as_ref() != Some(&digest(binding, &raw)) {
            bail!("answer checkpoint digest mismatch");
        }
        let saved: PipelineAnswer = serde_json::from_slice(&raw)?;
        if saved.context_sha256 != sha256_str(&saved.context)
            || saved.context_bytes != saved.context.len()
        {
            bail!("answer context digest mismatch");
        }
        Ok(Some(saved))
    }
}

fn digest(binding: &str, raw: &[u8]) -> String {
    sha256_str(&format!("{binding}:{}", sha256_hex(raw)))
}

pub(super) fn verified_history(stages: &[PipelineStage]) -> Result<String> {
    let identity: Vec<_> = stages
        .iter()
        .map(|s| {
            (
                &s.workspace_id,
                &s.session_id,
                &s.generation_id,
                &s.stream_id,
                &s.window_ids,
                &s.receipt_ids,
                &s.input_sha256,
                &s.verified_sha256,
                &s.processing_policy_id,
            )
        })
        .collect();
    Ok(sha256_hex(&serde_json::to_vec(&identity)?))
}
