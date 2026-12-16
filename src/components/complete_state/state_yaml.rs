// Copyright (c) 2026 Elektrobit Automotive GmbH
//
// This program and the accompanying materials are made available under the
// terms of the Apache License, Version 2.0 which is available at
// https://www.apache.org/licenses/LICENSE-2.0.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the
// License for the specific language governing permissions and limitations
// under the License.
//
// SPDX-License-Identifier: Apache-2.0

//! Parses the writable parts of CLI state documents.

use serde::{Deserialize, de::DeserializeOwned};
use serde_yaml::{Mapping, Value};
use std::collections::HashMap;

use crate::AnkaiosError;
use crate::ankaios_api::ank_base;

const DESIRED_STATE_KEY: &str = "desiredState";
const AGENTS_KEY: &str = "agents";
const TAGS_KEY: &str = "tags";

pub(super) fn parse(state_str: &str) -> Result<ank_base::CompleteState, AnkaiosError> {
    let value = serde_yaml::from_str(state_str)
        .map_err(|e| AnkaiosError::ManifestParsingError(e.to_string()))?;
    let Value::Mapping(mut state) = value else {
        return Err(AnkaiosError::ManifestParsingError(
            "State must be a mapping".to_owned(),
        ));
    };

    let desired_state = state
        .remove(DESIRED_STATE_KEY)
        .map(|desired_state_value| {
            parse_mapping::<DesiredStateUpdate>(desired_state_value, DESIRED_STATE_KEY)
        })
        .transpose()?
        .map(Into::into);
    let agents = state.remove(AGENTS_KEY).map(parse_agent_tags).transpose()?;

    Ok(ank_base::CompleteState {
        desired_state,
        agents,
        ..Default::default()
    })
}

fn parse_mapping<T: DeserializeOwned>(value: Value, field: &str) -> Result<T, AnkaiosError> {
    // serde_yaml accepts null as an empty map. An explicit null is not a mapping.
    if !value.is_mapping() {
        return Err(AnkaiosError::ManifestParsingError(format!(
            "{field} must be a mapping"
        )));
    }
    serde_yaml::from_value(value)
        .map_err(|e| AnkaiosError::ManifestParsingError(format!("{field}: {e}")))
}

fn parse_agent_tags(value: Value) -> Result<ank_base::AgentMap, AnkaiosError> {
    let agent_values = parse_mapping::<HashMap<String, Value>>(value, AGENTS_KEY)?;
    let agents = agent_values
        .into_iter()
        .map(|(name, agent_value)| {
            let agent_path = format!("{AGENTS_KEY}.{name}");
            let mut attributes = parse_mapping::<Mapping>(agent_value, &agent_path)?;
            let tags = attributes
                .remove(TAGS_KEY)
                .map(|tags_value| parse_mapping(tags_value, &format!("{agent_path}.{TAGS_KEY}")))
                .transpose()?
                .map(|tags| ank_base::Tags { tags });
            Ok((name, ank_base::AgentAttributes { tags, status: None }))
        })
        .collect::<Result<_, AnkaiosError>>()?;
    Ok(ank_base::AgentMap { agents })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesiredStateUpdate {
    api_version: String,
    workloads: Option<HashMap<String, WorkloadUpdate>>,
    configs: Option<HashMap<String, ank_base::ConfigItem>>,
}

impl From<DesiredStateUpdate> for ank_base::State {
    fn from(update: DesiredStateUpdate) -> Self {
        Self {
            api_version: update.api_version,
            workloads: update.workloads.map(|workloads| ank_base::WorkloadMap {
                workloads: workloads
                    .into_iter()
                    .map(|(name, workload)| (name, workload.into()))
                    .collect(),
            }),
            configs: update
                .configs
                .map(|configs| ank_base::ConfigMap { configs }),
        }
    }
}

// Unlike the manifest builder, a masked update must preserve omitted workload fields.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkloadUpdate {
    agent: Option<String>,
    restart_policy: Option<ank_base::RestartPolicy>,
    dependencies: Option<HashMap<String, ank_base::AddCondition>>,
    tags: Option<HashMap<String, String>>,
    runtime: Option<String>,
    runtime_config: Option<String>,
    control_interface_access: Option<ControlInterfaceAccessUpdate>,
    configs: Option<HashMap<String, String>>,
    files: Option<Vec<ank_base::File>>,
}

impl From<WorkloadUpdate> for ank_base::Workload {
    fn from(update: WorkloadUpdate) -> Self {
        Self {
            agent: update.agent,
            restart_policy: update.restart_policy.map(|policy| policy as i32),
            dependencies: update
                .dependencies
                .map(|dependencies| ank_base::Dependencies {
                    dependencies: dependencies
                        .into_iter()
                        .map(|(name, condition)| (name, condition as i32))
                        .collect(),
                }),
            tags: update.tags.map(|tags| ank_base::Tags { tags }),
            runtime: update.runtime,
            runtime_config: update.runtime_config,
            control_interface_access: update.control_interface_access.map(Into::into),
            configs: update
                .configs
                .map(|configs| ank_base::ConfigMappings { configs }),
            files: update.files.map(|files| ank_base::Files { files }),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlInterfaceAccessUpdate {
    #[serde(default)]
    allow_rules: Vec<AccessRuleUpdate>,
    #[serde(default)]
    deny_rules: Vec<AccessRuleUpdate>,
}

impl From<ControlInterfaceAccessUpdate> for ank_base::ControlInterfaceAccess {
    fn from(update: ControlInterfaceAccessUpdate) -> Self {
        Self {
            allow_rules: update.allow_rules.into_iter().map(Into::into).collect(),
            deny_rules: update.deny_rules.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
enum AccessRuleUpdate {
    StateRule {
        operation: ank_base::ReadWriteEnum,
        #[serde(alias = "filterMask")]
        filter_masks: Vec<String>,
    },
    LogRule(ank_base::LogRule),
}

impl From<AccessRuleUpdate> for ank_base::AccessRightsRule {
    fn from(update: AccessRuleUpdate) -> Self {
        use ank_base::AccessRightsRuleEnum::{LogRule, StateRule};

        let rule = match update {
            AccessRuleUpdate::StateRule {
                operation,
                filter_masks,
            } => StateRule(ank_base::StateRule {
                operation: operation as i32,
                filter_masks,
            }),
            AccessRuleUpdate::LogRule(rule) => LogRule(rule),
        };
        Self {
            access_rights_rule_enum: Some(rule),
        }
    }
}

//////////////////////////////////////////////////////////////////////////////
//                 ########  #######    #########  #########                //
//                    ##     ##        ##             ##                    //
//                    ##     #####     #########      ##                    //
//                    ##     ##                ##     ##                    //
//                    ##     #######   #########      ##                    //
//////////////////////////////////////////////////////////////////////////////

#[cfg(test)]
mod tests {
    use super::{AnkaiosError, ank_base, parse};

    #[test]
    fn utest_from_state_yaml_json_with_unscheduled_workload() {
        let state_json = r#"
{
  "desiredState": {
    "apiVersion": "v1",
    "workloads": {
      "nginx_test": {
        "runtime": "podman",
        "restartPolicy": "NEVER",
        "agent": "",
        "runtimeConfig": "image: image/test",
        "dependencies": {"other": "ADD_COND_RUNNING"},
        "tags": {},
        "configs": {"localConfig": "config1"},
        "files": [{"mountPoint": "/etc/config", "data": "test data"}],
        "controlInterfaceAccess": {
          "allowRules": [
            {"type": "StateRule", "operation": "Read", "filterMasks": ["desiredState"]},
            {"type": "LogRule", "workloadNames": ["other"]}
          ]
        }
      }
    },
    "configs": {
      "config1": "value1"
    }
  }
}
"#;

        let state = parse(state_json).expect("CLI JSON should parse");
        let desired = state.desired_state.expect("desiredState should be present");
        let configs = desired.configs.expect("configs should be present").configs;
        assert_eq!(
            configs["config1"].config_item_enum,
            Some(ank_base::ConfigItemEnum::String("value1".to_owned()))
        );
        let workloads = desired
            .workloads
            .expect("workloads should be present")
            .workloads;
        let workload = &workloads["nginx_test"];
        assert_eq!(workload.agent.as_deref(), Some(""));
        assert_eq!(
            workload.runtime_config.as_deref(),
            Some("image: image/test")
        );
        assert_eq!(
            workload.restart_policy,
            Some(ank_base::RestartPolicy::Never as i32)
        );
        assert_eq!(
            workload.dependencies.as_ref().unwrap().dependencies["other"],
            ank_base::AddCondition::AddCondRunning as i32
        );
        assert!(workload.tags.as_ref().unwrap().tags.is_empty());
        assert_eq!(
            workload.configs.as_ref().unwrap().configs["localConfig"],
            "config1"
        );
        assert_eq!(
            workload.files.as_ref().unwrap().files,
            vec![ank_base::File {
                mount_point: "/etc/config".to_owned(),
                file_content: Some(ank_base::FileContent::Data("test data".to_owned())),
            }]
        );
        assert_eq!(
            workload
                .control_interface_access
                .as_ref()
                .unwrap()
                .allow_rules,
            vec![
                ank_base::AccessRightsRule {
                    access_rights_rule_enum: Some(ank_base::AccessRightsRuleEnum::StateRule(
                        ank_base::StateRule {
                            operation: ank_base::ReadWriteEnum::RwRead as i32,
                            filter_masks: vec!["desiredState".to_owned()],
                        },
                    )),
                },
                ank_base::AccessRightsRule {
                    access_rights_rule_enum: Some(ank_base::AccessRightsRuleEnum::LogRule(
                        ank_base::LogRule {
                            workload_names: vec!["other".to_owned()]
                        },
                    )),
                },
            ]
        );
    }

    #[test]
    fn utest_from_state_yaml_preserves_empty_and_omitted_configs() {
        for (yaml, expected) in [
            ("desiredState: {apiVersion: v1}", None),
            (
                "desiredState: {apiVersion: v1, configs: {}}",
                Some(ank_base::ConfigMap::default()),
            ),
        ] {
            let state = parse(yaml).expect("CLI YAML should parse");
            let desired = state.desired_state.expect("desiredState should be present");
            assert_eq!(desired.configs, expected);
        }
    }

    #[test]
    fn utest_from_state_yaml_preserves_empty_and_omitted_agent_tags() {
        let state =
            parse("agents: {agent_A: {tags: {}}, agent_B: {status: {freeMemory: 1024}}}").unwrap();
        assert!(state.desired_state.is_none());
        let agents = state.agents.unwrap().agents;
        assert_eq!(agents["agent_A"].tags, Some(ank_base::Tags::default()));
        assert!(agents["agent_B"].tags.is_none());
    }

    #[test]
    fn utest_from_state_yaml_rejects_malformed_writable_data() {
        for invalid_state in [
            "",
            "not a mapping",
            "null",
            "desiredState: []",
            "desiredState: {apiVersion: v1, workloads: {nginx: {restartPolicy: invalid}}}",
            "desiredState: {apiVersion: v1, configs: [value]}",
            "desiredState: {workloads: {nginx: {restartPolicy: ALWAYS}}}",
            "agents: []",
            "agents: null",
            "agents: {123: {tags: {zone: west}}}",
            "agents: {agent_A: []}",
            "agents: {agent_A: null}",
            "agents: {agent_A: {tags: [west]}}",
            "agents: {agent_A: {tags: null}}",
            "agents: {agent_A: {tags: {123: west}}}",
            "agents: {agent_A: {tags: {zone: false, other: valid}}}",
        ] {
            let result = parse(invalid_state);
            assert!(
                matches!(result, Err(AnkaiosError::ManifestParsingError(_))),
                "expected parsing error for {invalid_state:?}, got {result:?}"
            );
        }
    }
}
