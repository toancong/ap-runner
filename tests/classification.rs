//! Classification with TypeSafe, OpenAI and Gemini, CollectionChoice, events and the fake.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::classification::{Answer, CollectionChoice, FakeClassificationResponse, Question};
use laravel_ai::events::Classified;
use laravel_ai::{AiServiceProvider, Classification, Lab};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("TYPESAFE_API_KEY", "ts-key"),
            ("OPENAI_API_KEY", "sk-openai"),
            ("GEMINI_API_KEY", "gemini-key"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn options(pairs: &[(&str, &str)]) -> Map<String, serde_json::Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), json!(value)))
        .collect()
}

#[laravel::test(app = create)]
async fn typesafe_answers_questions(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake().with(
        "api.typesafe.ai/v1/systemone",
        json!({
            "answers": {
                "spam": { "type": "noul", "noul": 0.92 },
                "topic": { "type": "choice", "choice": "billing", "probabilities": { "billing": 0.8, "tech": 0.2 }, "confidence": 0.8 },
                "urgency": { "type": "score", "score": 1.6, "probabilities": { "0": 0.1, "1": 0.2, "2": 0.7 } },
            },
            "routing": { "model": "jev-3" },
            "usage": { "input_tokens": 30, "output_tokens": 3 },
        }),
    );

    let response = Classification::of("I was charged twice!!")?
        .question("spam", Question::boolean("Is this spam?"))
        .question(
            "topic",
            Question::choice("Which topic?", options(&[("billing", "Payments"), ("tech", "Bugs")]))?,
        )
        .question("urgency", Question::score("How urgent?", ["low", "medium", "high"])?)
        .classify()
        .await?;

    assert!(response.answer("spam")?.is_true(0.5));
    assert_eq!(response.answer("topic")?.choice(), Some("billing"));
    assert!((response.answer("topic")?.probability_of("tech") - 0.2).abs() < f64::EPSILON);
    assert_eq!(response.answer("urgency")?.level(), Some(2));
    assert_eq!(response.answer("urgency")?.label(), Some(&json!("high")));
    assert!((response.answer("urgency")?.normalized().unwrap() - 0.8).abs() < 1e-9);
    assert_eq!(response.meta.model.as_deref(), Some("jev-3"));
    assert_eq!(
        response.answer("missing").unwrap_err().to_string(),
        "No answer was returned for question [missing]."
    );
    http.assert_sent(|request| {
        request.data()
            == json!({
                "model": "jev-latest",
                "state": "I was charged twice!!",
                "questions": {
                    "spam": { "type": "noul", "instructions": "Is this spam?" },
                    "topic": { "type": "choice", "instructions": "Which topic?", "criteria": { "billing": "Payments", "tech": "Bugs" } },
                    "urgency": { "type": "score", "instructions": "How urgent?", "criteria": ["low", "medium", "high"] },
                },
            })
    });
    events.assert_dispatched_where::<Classified>(|event| event.prompt.asks("spam"));
    Ok(())
}

#[laravel::test(app = create)]
async fn openai_decisions(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/decisions",
        json!({
            "answers": [
                { "type": "predicate", "name": "spam", "probability": 0.1 },
                { "type": "choice", "name": "topic", "choice": "tech", "probabilities": [{ "value": "tech", "probability": 0.9 }, { "value": "billing", "probability": 0.1 }] },
            ],
            "model": "gpt-6-luna-2026",
        }),
    );

    let mut criteria = Map::new();
    criteria.insert("true".into(), json!("Advertising"));
    let response = Classification::of("The app crashes")?
        .question("spam", Question::boolean_with("Is this spam?", criteria)?)
        .question("topic", Question::choice_of("Which topic?", ["billing", "tech"])?)
        .provider(Lab::OpenAI)
        .classify()
        .await?;

    assert!(!response.answer("spam")?.is_true(0.5));
    assert_eq!(response.answer("topic")?.choice(), Some("tech"));
    assert_eq!(response.meta.model.as_deref(), Some("gpt-6-luna-2026"));
    http.assert_sent(|request| {
        request.data()["questions"]
            == json!([
                { "type": "predicate", "name": "spam", "instructions": "Is this spam?\n\nTrue: Advertising" },
                { "type": "choice", "name": "topic", "instructions": "Which topic?", "choices": [{ "value": "billing" }, { "value": "tech" }] },
            ])
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn questions_and_states_are_checked(_app: Application) {
    assert_eq!(
        Classification::of(" ").unwrap_err().to_string(),
        "A non-blank state is required to classify."
    );
    assert_eq!(
        Question::choice_of("?", ["only"]).unwrap_err().to_string(),
        "A choice question requires at least two options."
    );
    assert_eq!(
        Question::score("?", ["one"]).unwrap_err().to_string(),
        "A score question requires a list of at least two levels."
    );
    let error = Classification::of("x").unwrap().classify().await.unwrap_err();
    assert_eq!(error.to_string(), "At least one question is required to classify.");
}

#[laravel::test(app = create)]
async fn classification_is_faked(_app: Application) -> laravel::Result<()> {
    let _fake = Classification::fake([FakeClassificationResponse::from(vec![(
        "spam",
        Answer::Boolean { probability: 1.0 },
    )])]);

    let response = Classification::of("Buy now")?
        .question("spam", Question::boolean("Spam?"))
        .question("topic", Question::choice_of("Topic?", ["a", "b"])?)
        .classify()
        .await?;

    assert!(response.answer("spam")?.is_true(0.5));
    assert!(matches!(response.answer("topic")?.choice(), Some("a" | "b")));
    Classification::assert_classified(|prompt| prompt.contains("Buy") && prompt.asks("topic"));
    Classification::assert_not_classified(|prompt| prompt.contains("Sell"));
    Ok(())
}

#[laravel::test(app = create)]
async fn collection_choices_pick_an_item(_app: Application) -> laravel::Result<()> {
    #[derive(Clone, Debug, PartialEq)]
    struct Team {
        slug: &'static str,
    }

    let _fake = Classification::fake_using(|_| {
        let mut probabilities = Map::new();
        probabilities.insert("sales".into(), json!(0.7));
        probabilities.insert("support".into(), json!(0.3));
        Some(FakeClassificationResponse::from(vec![(
            "decision",
            Answer::Choice {
                choice: "sales".into(),
                probabilities,
                confidence: Some(0.7),
            },
        )]))
    });
    let teams = CollectionChoice::new(
        [Team { slug: "sales" }, Team { slug: "support" }],
        |team| team.slug.to_owned(),
        None,
    )?;

    let picked = teams
        .decide("Which team?", "I want a quote", None, None, None, None)
        .await?;
    let unsure = teams.decide("Which team?", "Hmm", Some(0.9), None, None, None).await?;

    assert_eq!(picked, Some(Team { slug: "sales" }));
    assert_eq!(unsure, None);
    Ok(())
}
