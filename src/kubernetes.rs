use crate::{
    Result, release,
    store::{Store, hex},
};
use clap::{Args, builder::NonEmptyStringValueParser};
use serde_json::{Value, json};
use std::process::Command;

#[derive(Args)]
pub struct Target {
    /// Deployment whose pod template supplies the desired image
    #[arg(long, required = false, required_unless_present = "against", conflicts_with = "against", value_parser = NonEmptyStringValueParser::new())]
    deployment: String,
    /// Explicit kubeconfig context
    #[arg(long, required = false, required_unless_present = "against", conflicts_with = "against", value_parser = NonEmptyStringValueParser::new())]
    context: String,
    /// Namespace containing the Deployment
    #[arg(long, required = false, required_unless_present = "against", conflicts_with = "against", value_parser = NonEmptyStringValueParser::new())]
    namespace: String,
    /// Regular container in the Deployment pod template
    #[arg(long, required = false, required_unless_present = "against", conflicts_with = "against", value_parser = NonEmptyStringValueParser::new())]
    container: String,
}

impl Target {
    pub fn plan(&self, cache: &Store, release_id: &str, destination: &str) -> Result<Value> {
        let result = Command::new("kubectl")
            .args([
                format!("--context={}", self.context),
                format!("--namespace={}", self.namespace),
            ])
            .args(["--request-timeout=15s", "get", "-o", "json"])
            .arg(format!("deployment.apps/{}", self.deployment))
            .output()
            .map_err(|e| format!("could not run kubectl: {e}"))?;
        if !result.status.success() {
            return Err(format!(
                "kubectl get Deployment {} in {}/{} failed: {}",
                self.deployment,
                self.context,
                self.namespace,
                String::from_utf8_lossy(&result.stderr).trim()
            )
            .into());
        }
        let deployment: Value = serde_json::from_slice(&result.stdout)?;
        let image = desired_image(&deployment, &self.container)?;
        let mut report = release::plan(cache, release_id, image, destination)?;
        report["baseline_source"] = json!({"state":"desired","context":self.context,
            "namespace":self.namespace,"deployment":self.deployment,"container":self.container,"image":image});
        Ok(report)
    }
}

fn desired_image<'a>(deployment: &'a Value, name: &str) -> Result<&'a str> {
    let containers = deployment
        .pointer("/spec/template/spec/containers")
        .and_then(Value::as_array)
        .ok_or("Deployment lacks spec.template.spec.containers")?;
    let container = containers
        .iter()
        .find(|c| c["name"] == name)
        .ok_or_else(|| format!("container {name:?} is missing from the Deployment pod template"))?;
    let image = container["image"]
        .as_str()
        .ok_or("container lacks an image reference")?;
    if image.starts_with("oci:") {
        return Err("Deployment image must refer to a registry repository".into());
    }
    let (_, id) = image
        .rsplit_once('@')
        .ok_or("Deployment image must be pinned by digest (repository@sha256:...)")?;
    hex(id)?;
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_named_regular_container_from_desired_template() {
        let image = format!("localhost:5500/iris:v1@sha256:{}", "a".repeat(64));
        let d = json!({"spec":{"template":{"spec":{
            "initContainers":[{"name":"init","image":"init-image"}],
            "containers":[{"name":"sidecar","image":"other"},{"name":"classifier","image":image}]}}},
            "status":{"containerStatuses":[{"name":"classifier","image":"old"}]}});
        assert_eq!(desired_image(&d, "classifier").unwrap(), image);
        assert!(desired_image(&d, "init").is_err());
    }
    #[test]
    fn rejects_mutable_or_invalid_workload_images() {
        for image in [
            "localhost/iris:v1",
            "localhost/iris@sha256:bad",
            "oci:/tmp/image",
        ] {
            let d = json!({"spec":{"template":{"spec":{"containers":[{"name":"iris","image":image}]}}}});
            assert!(desired_image(&d, "iris").is_err(), "{image}");
        }
    }
}
